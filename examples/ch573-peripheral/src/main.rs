//! CH573 P4 finite LE 1M peripheral: connectable ADV_IND, CONNECT_IND,
//! connection events and LL control. No GATT Host and no HCI bridge.
//!
//! One stage, one image: advertising listens for CONNECT_IND on 37/38/39,
//! an accepted link is serviced by the shared `ll::link` session, and a
//! disconnect returns to advertising until the finite run ends.
//! See README.md for the timing model, the capture gate and the non-claims.

#![no_std]
#![no_main]

use core::cell::Cell;

use ch5xx_hal as hal;
use hal::rcc;
use qingke_rt::entry;
use wchble::crypto::{AesEngine, AesEngineError};
use wchble::hci::connection::{ConnectionInfo, RadioRequest, TxAcl, TxTag};
use wchble::hci::runner::LtkReply;
use wchble::ll::adv::AdvState;
use wchble::ll::conn::ConnectParams;
use wchble::ll::link::{self, AclReply, Control, LinkHost, Session, X1Snapshot};
use wchble::rf::family::ch573::{
    arm_end_ticks, link_arm_max_us, link_capture_reloads, link_done_lag_ticks, link_stop_max_us,
    link_tx_rx_max_ticks, link_tx_rx_samples, tx_exit_ticks, Ch573Radio, RxPoll,
};
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, LinkRadio, PhyMode, Radio};
use wchble::time::{ExtendingTicks, InstantUs, TickRate};
use {panic_halt as _, portable_atomic as _};

mod upper;

/// 120 s; `--features long-run` gives 360 s (same output path).
#[no_mangle]
#[used]
pub static RUN_SECONDS: u32 = if cfg!(feature = "long-run") {
    360
} else if cfg!(feature = "clock-bench") {
    5
} else if cfg!(all(feature = "data-gate", feature = "window-diag")) {
    5
} else if cfg!(feature = "first-gate") {
    40
} else if cfg!(any(feature = "capture-gate", feature = "peer-spy")) {
    30
} else {
    120
};

#[cfg(not(feature = "first-gate"))]
const CHANNELS: [u8; 3] = [37, 38, 39];
#[cfg(feature = "first-gate")]
const CHANNELS: [u8; 1] = [37];
/// 2 ms counted listen chained onto each advertisement.
const ADV_LISTEN_HALF_US: u32 = 4_000;
/// Host-side bound over the counted listen.
const ADV_WATCHDOG_US: u32 = 3_000;
/// Start-to-start advertising interval (BLE minimum is 20 ms).
const ADV_INTERVAL_US: u32 = 30_000;
/// Engine rest before the DMA buffers are reused.
const STOP_DELAY_US: u32 = 2_000;

const ADV_AA: u32 = 0x8e89_bed6;
const ADV_CRC_INIT: u32 = 0x55_5555;

/// AdvA printed as C2:FF:EE:00:00:74 (random, TxAdd=1).
const OWN_ADDR: [u8; 6] = [0x74, 0x00, 0x00, 0xee, 0xff, 0xc2];
const ADV_RANDOM: bool = true;
/// Flags + complete local name `wch573-p4` (AD length 10 = type + 9 chars).
const ADV_DATA: [u8; 14] = [
    2, 0x01, 0x06, 10, 0x09, b'w', b'c', b'h', b'5', b'7', b'3', b'-', b'p', b'4',
];
const P3_FEATURES: [u8; 8] = [0; 8];
const P3_PAYLOAD_LIMIT: usize = 27;

// STATS includes shared-link slots and example-specific fields. Gate counters
// use a separate array so receive latency and link counters cannot overwrite them.
const MAGIC: usize = 0;
const VERSION: usize = 1;
const STAGE: usize = 2;
const ADV_CRC_ERR: usize = 3;
const RUN_SECONDS_STAT: usize = 4;
const ADV_TX: usize = 5;
const ADV_TX_ERR: usize = 10;
const ADV_LISTEN: usize = 11;
const CONN_SEEN: usize = 12;
const CONN_ACCEPTED: usize = 13;
const CONN_REJECTED: usize = 14;
const STOP_MAX: usize = 22;
const RUN_US: usize = 32;
const FINAL_CMD: usize = 33;
const FINAL_MODE: usize = 34;
const CLOCK_HZ: usize = 35;
const ARM_MAX: usize = 39;
const TXRX_MAX: usize = 40;
const RELOADS: usize = 45;
const LAST_RX_LEN: usize = 46;
const LAST_TX_LEN: usize = 47;
const CONN_END: usize = 48;
const FIRST_EVENT: usize = 49;
const CHSEL: usize = 50;
const FIRST_ANCHOR: usize = 15; // link-owned, read back per connection
const EVENTS: usize = 16; // link-owned, read back per connection
const LAST_HEADER: usize = 42;
const LAST_INTERVAL: usize = 53;
const LAST_TIMEOUT: usize = 61;
const RECONNECTS: usize = 62; // also the close reason of the last link
/// SCAN_REQ seen, valid, response sent, response late, response error.
#[no_mangle]
#[used]
pub static mut SCAN_DIAG: [u32; 5] = [0; 5];
/// Post-response diagnostic only: event, channel, RX header/len, TX header,
/// sequence, handled and pre-transmit latency. The count is cumulative.
#[cfg(feature = "late-diag")]
#[no_mangle]
#[used]
pub static mut LATE_TRACE: [[u32; 8]; 4] = [[0; 8]; 4];
#[cfg(feature = "late-diag")]
#[no_mangle]
#[used]
pub static mut LATE_TRACE_COUNT: u32 = 0;
#[cfg(any(feature = "capture-gate", feature = "data-gate"))]
#[no_mangle]
static mut GATE_STATS: [u32; 3] = [0; 3];
#[cfg(any(feature = "capture-gate", feature = "data-gate"))]
const GATE_PACKETS: usize = 0;
#[cfg(feature = "data-gate")]
const GATE_MATCH: usize = 1;
#[cfg(feature = "data-gate")]
const GATE_ANY: usize = 2;
#[cfg(any(feature = "capture-gate", feature = "data-gate"))]
fn gate_inc(index: usize) {
    unsafe {
        let slot = core::ptr::addr_of_mut!(GATE_STATS).cast::<u32>().add(index);
        slot.write_volatile(slot.read_volatile().wrapping_add(1));
    }
}
#[cfg(feature = "data-gate")]
#[no_mangle]
#[used]
pub static mut DATA_LOG: [[u32; 3]; 16] = [[0; 3]; 16];
#[cfg(feature = "data-gate")]
#[no_mangle]
#[used]
pub static mut DATA_LOGN: u32 = 0;
/// Within-run AA sweep: the same transmitter cycles six AAs every 5 ms and
/// this receiver cycles the same list per 30 ms window.
#[cfg(feature = "data-gate")]
#[no_mangle]
#[used]
pub static mut ALT_ANY: [u32; 6] = [0; 6];
#[cfg(feature = "data-gate")]
#[no_mangle]
#[used]
pub static mut ALT_OK: [u32; 6] = [0; 6];
#[cfg(feature = "data-gate")]
#[no_mangle]
#[used]
pub static mut ALT_WINS: [u32; 6] = [0; 6];
/// Bitmask per RX slot of the transmitter slots whose payload was accepted:
/// separates a TX-side AA latch from a fixed RX comparator.
#[cfg(feature = "data-gate")]
#[no_mangle]
#[used]
pub static mut ALT_SRC: [u32; 6] = [0; 6];
#[cfg(any(feature = "data-gate", feature = "tx-sweep"))]
const ALT_AAS: [(u32, u32); 6] = [
    (0x8e89_bed6, 0x55_5555), // adv AA control
    (0x7176_4129, 0x55_5555), // vendor RF_PHY AA control
    (0x8a3f_1c2d, 0x55_5555), // FC
    (0x8e89_bed7, 0x55_5555), // ADV+1
    (0x1726_7162, 0x55_5555), // LWNS example AA
    (0x2bb0_a107, 0x55_5555), // Android-chosen AA (s2-run34)
];
/// Fixed-AA data-gate legs: one listening AA per build so the CH585 can send
/// the FC and advertising controls through the same scheduled TX call.
#[cfg(feature = "data-gate-fc")]
const GATE_AAS: [(u32, u32); 1] = [(0x8a3f_1c2d, 0x00_5a_1b_2c)];
#[cfg(feature = "data-gate-adv")]
const GATE_AAS: [(u32, u32); 1] = [(0x8e89_bed6, 0x55_5555)];
#[cfg(all(
    feature = "data-gate",
    not(any(feature = "data-gate-fc", feature = "data-gate-adv"))
))]
const GATE_AAS: [(u32, u32); 6] = ALT_AAS;
/// Cross-chip TX sweep: the CH585 receiver cycles the same six AAs and tags
/// the payload with the slot index (byte 2).
#[cfg(feature = "tx-sweep")]
const TXS_AAS: [(u32, u32); 6] = ALT_AAS;
#[cfg(feature = "tx-sweep")]
#[no_mangle]
#[used]
pub static mut TXS_SENT: [u32; 6] = [0; 6];
#[cfg(feature = "tx-sweep")]
#[no_mangle]
#[used]
pub static mut TXS_ERR: [u32; 6] = [0; 6];

/// AA oracle: the CH585 `oracle-tx` sends one fixed failing AA; this receiver
/// scans likely emission transforms to learn what actually leaves the chip.
#[cfg(feature = "aa-oracle")]
const ORACLE_CRC: u32 = 0x5a_1b2c;
#[cfg(feature = "aa-oracle")]
const ORACLE_AAS: [u32; 47] = [
    0x8a3f1c2d, 0x75c0e3d2, 0xb438fc51, 0x2d1c3f8a, 0x51fc38b4, // identity..revbyte
    0x147e385b, 0xc51f8e16, 0x28fc70b6, 0x628fc70b, // rotl/rotr 1-2
    0x51f8e16c, 0xb147e385, 0xa3f1c2d8, 0xd8a3f1c2, // rotl/rotr 3-4
    0x8a3f1c2c, 0x8a3f1c2f, 0x8a3f1c29, 0x8a3f1c25, // flip 0-3
    0x8a3f1c3d, 0x8a3f1c0d, 0x8a3f1c6d, 0x8a3f1cad, // flip 4-7
    0x8a3f1d2d, 0x8a3f1e2d, 0x8a3f182d, 0x8a3f142d, // flip 8-11
    0x8a3f0c2d, 0x8a3f3c2d, 0x8a3f5c2d, 0x8a3f9c2d, // flip 12-15
    0x8a3e1c2d, 0x8a3d1c2d, 0x8a3b1c2d, 0x8a371c2d, // flip 16-19
    0x8a2f1c2d, 0x8a1f1c2d, 0x8a7f1c2d, 0x8abf1c2d, // flip 20-23
    0x8b3f1c2d, 0x883f1c2d, 0x8e3f1c2d, 0x823f1c2d, // flip 24-27
    0x9a3f1c2d, 0xaa3f1c2d, 0xca3f1c2d, 0x0a3f1c2d, // flip 28-31
    0x8e89bed6, 0x71764129, // controls: never transmitted in this mode
];
#[cfg(feature = "aa-oracle")]
#[no_mangle]
#[used]
pub static mut OR_WINS: [u32; 47] = [0; 47];
#[cfg(feature = "aa-oracle")]
#[no_mangle]
#[used]
pub static mut OR_OK: [u32; 47] = [0; 47];
#[cfg(feature = "aa-oracle")]
#[no_mangle]
#[used]
pub static mut OR_TAG: [u32; 47] = [0; 47];

#[cfg(feature = "rx-probe")]
mod probe {
    use super::*;

    /// Probe counters: attempts, hits per CSA seed, last hit details.
    #[no_mangle]
    #[used]
    pub static mut PROBE_ATTEMPTS: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_HITS0: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_HITS1: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_HITS2: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_HDR: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_LEN: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_SEGMENT: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_DELAY_US: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_CHANNEL: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_HIT_CAND: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_WO: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_HOP: u32 = 0;
    /// Channels that produced a packet: two 32-bit bitset words.
    #[no_mangle]
    #[used]
    pub static mut PROBE_HIT_MASK: [u32; 2] = [0; 2];
    /// Params of the attempt that produced the last hit.
    #[no_mangle]
    #[used]
    pub static mut PROBE_HIT_HOP: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_HIT_WO: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut PROBE_HIT_MAP: [u32; 2] = [0; 2];
    #[no_mangle]
    #[used]
    pub static mut PROBE_HIT_INTERVAL: u32 = 0;
    /// Scout log: per attempt, packets heard as [channel, delay_us, header, len].
    #[no_mangle]
    #[used]
    pub static mut PROBE_LOG: [[u32; 4]; 24] = [[0; 4]; 24];
    #[no_mangle]
    #[used]
    pub static mut PROBE_LOGN: u32 = 0;
    /// Params of the productive sweep: hop, win_offset, interval, map[0..3], map[4].
    #[no_mangle]
    #[used]
    pub static mut PROBE_CFG: [u32; 6] = [0; 6];
    /// Per-channel listen windows / packets heard, indexed by channel 0..36.
    #[no_mangle]
    #[used]
    pub static mut PROBE_CH_ATT: [u32; 37] = [0; 37];
    #[no_mangle]
    #[used]
    pub static mut PROBE_CH_HITS: [u32; 37] = [0; 37];
    /// Delay of the first packet heard per channel, 0xFFFF_FFFF = never.
    #[no_mangle]
    #[used]
    pub static mut PROBE_CH_FIRST: [u32; 37] = [0xFFFF_FFFF; 37];

    /// After the CONNECT_IND, listen 220 ms on channel `attempt % 37` with the
    /// CI's own AA/CRC; the hit histogram identifies the central's real map
    /// without trusting the sniffer's CI decode.
    pub fn first_event(
        radio: &mut Ch573Radio,
        clock: &Clock,
        host: &mut P4Host<'_>,
        rx: &mut DmaBuf<RX_DMA_MIN>,
        params: ConnectParams,
        end: u32,
    ) {
        use wchble::ll::link::RxResult;
        let attempt = unsafe {
            PROBE_ATTEMPTS += 1;
            PROBE_ATTEMPTS
        };
        let channel = (attempt % 37) as u8;
        radio.set_aa_crc(params.access_addr, params.crc_init);
        let _ = radio.set_channel(channel);
        unsafe {
            PROBE_CH_ATT[usize::from(channel)] += 1;
            PROBE_LOGN = 0;
            PROBE_CFG = [
                u32::from(params.hop),
                u32::from(params.win_offset),
                u32::from(params.interval),
                u32::from_le_bytes([
                    params.channel_map[0],
                    params.channel_map[1],
                    params.channel_map[2],
                    params.channel_map[3],
                ]),
                u32::from(params.channel_map[4]),
                u32::from(channel),
            ];
        }
        // One channel per attempt, cycling all 37: a hit histogram over many
        // connections shows the Central's real channel map without trusting
        // the CONNECT_IND parse.
        // The Central stops within ~200 ms of the CONNECT_IND when nobody
        // answers; a 220 ms window covers every retransmission and leaves the
        // advertiser alive long enough for the next attempt.
        let stop = end.wrapping_add(220_000);
        loop {
            if reached(clock.now_us(), stop) {
                break;
            }
            let until = clock.now_us().wrapping_add(20_000);
            // SAFETY: rx is a static DMA buffer; Stopped parks without reuse.
            let result =
                unsafe { link::receive(radio, clock, host, rx, until, until, 700, &mut [0u32; 2]) };
            if matches!(result, RxResult::Stopped) {
                park();
            }
            if let RxResult::Packet(packet) = result {
                let header = if packet.len >= 2 { rx.0[0] } else { 0 };
                unsafe {
                    let ch = usize::from(channel);
                    PROBE_CH_HITS[ch] += 1;
                    if PROBE_CH_FIRST[ch] == 0xFFFF_FFFF {
                        PROBE_CH_FIRST[ch] = packet.end.wrapping_sub(end);
                    }
                    if (PROBE_LOGN as usize) < PROBE_LOG.len() {
                        let n = PROBE_LOGN as usize;
                        PROBE_LOG[n] = [
                            u32::from(channel),
                            packet.end.wrapping_sub(end),
                            u32::from(header),
                            u32::from(packet.len as u8) | (u32::from(!packet.crc_ok) << 8),
                        ];
                        PROBE_LOGN += 1;
                        PROBE_HITS0 += 1;
                    }
                }
            }
            stop_or_park(radio, clock);
        }
    }
}

/// Blind first-event TX: proves the predicted anchor/channel without RX.
#[cfg(feature = "blind-tx")]
mod blind {
    use super::*;
    use wchble::ll::conn::PeripheralConnection;
    use wchble::ll::link::RxResult;

    #[no_mangle]
    #[used]
    pub static mut BLIND_ANCHOR_REL: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut BLIND_PRED_CH: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut BLIND_TX_RESULT: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut BLIND_HITS: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut BLIND_LOG: [[u32; 4]; 16] = [[0; 4]; 16];
    #[no_mangle]
    #[used]
    pub static mut BLIND_LOGN: u32 = 0;
    /// Fixed TX storage: the DMA may still read it after a failed stop.
    #[link_section = ".dma_buffer"]
    static BLIND_FRAME: DmaCell<2> = DmaCell::new();

    /// One Empty PDU at `anchor + 278` (150 us T_IFS after an 8-byte PDU),
    /// then listen on the same channel to see the Central's reaction.
    pub fn first_event(
        radio: &mut Ch573Radio,
        clock: &Clock,
        host: &mut P4Host<'_>,
        rx: &mut DmaBuf<RX_DMA_MIN>,
        params: ConnectParams,
        end: u32,
    ) {
        let conn = PeripheralConnection::new(params, end, false);
        let anchor = conn.event_start_us();
        let channel = conn.channel();
        unsafe {
            BLIND_ANCHOR_REL = anchor.wrapping_sub(end);
            BLIND_PRED_CH = u32::from(channel);
        }
        radio.set_aa_crc(params.access_addr, params.crc_init);
        let _ = radio.set_channel(channel);
        // LLID=1 empty, NESN=1 (ack the Central's SN=0 first PDU).
        // SAFETY: single-threaded use of fixed DMA storage.
        let frame = unsafe { &mut *BLIND_FRAME.0.get() };
        frame.0 = [0x05, 0x00];
        let result = unsafe { radio.tx_basic(clock, &frame.0, 0, Some(anchor.wrapping_add(278))) };
        unsafe { BLIND_TX_RESULT = u32::from(result.is_ok()) };
        stop_or_park(radio, clock);
        let stop = end.wrapping_add(300_000);
        while !reached(clock.now_us(), stop) {
            let until = clock.now_us().wrapping_add(20_000);
            // SAFETY: rx is a static DMA buffer; Stopped parks without reuse.
            match unsafe {
                link::receive(radio, clock, host, rx, until, until, 700, &mut [0u32; 2])
            } {
                RxResult::Packet(packet) => unsafe {
                    BLIND_HITS += 1;
                    if (BLIND_LOGN as usize) < BLIND_LOG.len() {
                        let n = BLIND_LOGN as usize;
                        BLIND_LOG[n] = [
                            u32::from(channel),
                            packet.end.wrapping_sub(end),
                            u32::from(rx.0[0]),
                            u32::from(packet.len as u8) | (u32::from(!packet.crc_ok) << 8),
                        ];
                        BLIND_LOGN += 1;
                    }
                },
                RxResult::Stopped => park(),
                _ => stop_or_park(radio, clock),
            }
        }
    }
}

/// Post-CONNECT_IND deafness probe: listen on ch7 for the CH585 frame.
#[cfg(feature = "deaf-gate")]
mod deaf {
    use super::*;
    use wchble::ll::link::RxResult;

    #[no_mangle]
    #[used]
    pub static mut DEAF_FIRST_US: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut DEAF_COUNT: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut DEAF_CONNS: u32 = 0;
    #[no_mangle]
    #[used]
    pub static mut DEAF_LAST_US: u32 = 0;

    pub fn after(
        radio: &mut Ch573Radio,
        clock: &Clock,
        host: &mut P4Host<'_>,
        rx: &mut DmaBuf<RX_DMA_MIN>,
        end: u32,
    ) {
        unsafe { DEAF_CONNS += 1 };
        radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
        let _ = radio.set_channel(7);
        let stop = end.wrapping_add(500_000);
        let mut first = 0u32;
        while !reached(clock.now_us(), stop) {
            let until = clock.now_us().wrapping_add(10_000);
            // SAFETY: rx is a static DMA buffer; Stopped parks without reuse.
            match unsafe {
                link::receive(radio, clock, host, rx, until, until, 700, &mut [0u32; 2])
            } {
                RxResult::Packet(packet) => {
                    if packet.crc_ok
                        && packet.len == 8
                        && rx.0[..8] == [0x07, 0x06, 0x0c, 0x09, 0, 0, 0, 0]
                    {
                        let delay = packet.end.wrapping_sub(end);
                        if first == 0 {
                            first = delay;
                        }
                        unsafe {
                            DEAF_COUNT += 1;
                            DEAF_LAST_US = delay;
                            if DEAF_FIRST_US == 0 {
                                DEAF_FIRST_US = delay;
                            }
                        }
                    }
                }
                RxResult::Stopped => park(),
                _ => stop_or_park(radio, clock),
            }
        }
    }
}

const STAGE_INIT: u32 = 1;
const STAGE_ADV: u32 = 2;
const STAGE_CONNECTED: u32 = 3;
const STAGE_DONE: u32 = 9;
const STAGE_INIT_FAIL: u32 = 0xe1;
const STAGE_STOP_FAIL: u32 = 0xee;

fn put(i: usize, v: u32) {
    unsafe {
        core::ptr::addr_of_mut!(STATS)
            .cast::<u32>()
            .add(i)
            .write_volatile(v)
    }
}
fn get(i: usize) -> u32 {
    unsafe {
        core::ptr::addr_of!(STATS)
            .cast::<u32>()
            .add(i)
            .read_volatile()
    }
}
fn inc(i: usize) {
    put(i, get(i).wrapping_add(1));
}
fn park() -> ! {
    loop {
        core::hint::spin_loop();
    }
}
/// Stop the engine and park unless idle is confirmed; callers must not reuse DMA.
fn stop_or_park(radio: &mut Ch573Radio, clock: &Clock) {
    if !radio.stop(clock) {
        put(STAGE, STAGE_STOP_FAIL);
        park();
    }
}
fn reached(now: u32, deadline: u32) -> bool {
    now.wrapping_sub(deadline) as i32 >= 0
}

/// CPU writer only; never touched by the DMA engine.
#[no_mangle]
static mut STATS: [u32; 64] = [0; 64];

#[cfg(feature = "peer-spy")]
#[no_mangle]
static mut SPY_CI: [u8; 36] = [0; 36];
/// CI end, first-window start/end, channel, arm times, result, length,
/// header, CRC verdict and reload delta.
#[cfg(feature = "peer-spy")]
#[no_mangle]
static mut SPY_RESULT: [u32; 12] = [0; 12];
#[cfg(feature = "peer-spy")]
#[no_mangle]
static mut SPY_DEBUG: [u32; 8] = [0; 8];

/// First capture-gate frames: end time, length, first four AdvA bytes, and
/// remaining AdvA bytes plus header, and reloads in that receive call.
/// Test-only, written after radio stop.
#[cfg(feature = "capture-gate")]
#[no_mangle]
static mut GATE_TRACE: [[u32; 5]; 16] = [[0; 5]; 16];
#[cfg(feature = "capture-gate")]
#[no_mangle]
static mut GATE_TRACE_COUNT: u32 = 0;

// Diagnostic only: fill the unused space below the current main stack frame.
// The protected 512 bytes account for this call and the live main frame;
// this measures a lower bound on peak stack use, not every possible path.
#[cfg(feature = "stack-diag")]
#[no_mangle]
static mut STACK_DIAG: [u32; 4] = [0; 4];

#[cfg(feature = "stack-diag")]
#[inline(never)]
fn stack_watermark_init() {
    extern "C" {
        static __sheap: u8;
    }
    let sp: usize;
    unsafe { core::arch::asm!("mv {}, sp", out(reg) sp, options(nomem, nostack)) };
    let start = (core::ptr::addr_of!(__sheap) as usize + 3) & !3;
    let end = sp.saturating_sub(512) & !3;
    unsafe {
        STACK_DIAG = [start as u32, end as u32, 0, sp as u32];
        if end > start {
            for addr in (start..end).step_by(4) {
                (addr as *mut u32).write_volatile(0xa55a_69c3);
            }
        }
    }
}

#[cfg(feature = "stack-diag")]
#[inline(never)]
fn stack_watermark_finish() {
    unsafe {
        let start = STACK_DIAG[0] as usize;
        let end = STACK_DIAG[1] as usize;
        let mut first_changed = end;
        for addr in (start..end).step_by(4) {
            if (addr as *const u32).read_volatile() != 0xa55a_69c3 {
                first_changed = addr;
                break;
            }
        }
        STACK_DIAG[2] = first_changed as u32;
    }
}

/// Capture-to-RX_DONE lag of the last ADV receive (bring-up diagnostic).
#[no_mangle]
#[used]
pub static mut LAG_TICKS: u32 = 0;
/// µs from the ADV TX completion to the observed RX_DONE (bring-up).
#[no_mangle]
#[used]
pub static mut RX_DELAY_US: u32 = 0;
/// µs from the ADV TX-done tick to the chained RX arm (bring-up).
#[no_mangle]
#[used]
pub static mut TX_ARM_US: u32 = 0;
/// Parsed CONNECT_IND hop/win fields and the raw tail bytes (bring-up).
#[no_mangle]
#[used]
pub static mut CI_DIAG: u32 = 0;
#[no_mangle]
#[used]
pub static mut CI_TAIL: u32 = 0;
/// Last accepted CONNECT_IND as received by this board (bring-up).
#[no_mangle]
#[used]
pub static mut CI_RAW: [u8; 40] = [0; 40];
/// First four accepted CONNECT_IND PDUs, before the connection event loop.
#[cfg(feature = "ci-compare")]
#[no_mangle]
#[used]
pub static mut CI_COMPARE: [[u8; 36]; 4] = [[0; 36]; 4];
#[cfg(feature = "ci-compare")]
#[no_mangle]
#[used]
pub static mut CI_COMPARE_US: [u32; 4] = [0; 4];
#[cfg(feature = "ci-compare")]
#[no_mangle]
#[used]
pub static mut CI_COMPARE_COUNT: u32 = 0;
/// For each saved CI: first-window end time, channel, header, length, CRC,
/// and cumulative captured/reload count. Zero end means no packet recorded.
#[cfg(feature = "first-gate")]
#[no_mangle]
#[used]
pub static mut FIRST_GATE: [[u32; 6]; 4] = [[0; 6]; 4];
/// First request's RX arms: event, channel, start and return relative to CI.
#[cfg(feature = "ci-compare")]
#[no_mangle]
#[used]
pub static mut CI_ARM_TRACE: [[u32; 4]; 8] = [[0; 4]; 8];
#[cfg(feature = "ci-compare")]
#[no_mangle]
#[used]
pub static mut CI_ARM_COUNT: u32 = 0;
// Diagnostic images reserve more stack by keeping only the latest four
// connection summaries, matching the four saved CONNECT_IND packets.
const CI_LOG_CAP: usize = if cfg!(feature = "ci-compare") { 4 } else { 32 };
/// Per-connection outcome: wo | hop<<8 | win<<16 | first<<24.
#[no_mangle]
#[used]
pub static mut CI_LOG: [u32; CI_LOG_CAP] = [0; CI_LOG_CAP];
/// Events armed for the same connection, matching `CI_LOG`.
#[no_mangle]
#[used]
pub static mut CI_LOG_EVENTS: [u32; CI_LOG_CAP] = [0; CI_LOG_CAP];
/// Connection access address of the same CONNECT_IND, matching `CI_LOG`.
#[no_mangle]
#[used]
pub static mut CI_AAS: [u32; CI_LOG_CAP] = [0; CI_LOG_CAP];
/// Adv channel the CONNECT_IND arrived on, matching `CI_LOG`.
#[no_mangle]
#[used]
pub static mut CI_CH: [u32; CI_LOG_CAP] = [0; CI_LOG_CAP];
/// Number of `CI_LOG` entries written (the array wraps at `CI_LOG_CAP`).
#[no_mangle]
#[used]
pub static mut CI_LOG_N: u32 = 0;

#[repr(align(4))]
struct DmaCell<const N: usize>(core::cell::UnsafeCell<DmaBuf<N>>);

// SAFETY: single-threaded firmware; each buffer is used only from `main`.
unsafe impl<const N: usize> Sync for DmaCell<N> {}

impl<const N: usize> DmaCell<N> {
    const fn new() -> Self {
        Self(core::cell::UnsafeCell::new(DmaBuf([0; N])))
    }
}

/// Scratch owned by the driver (DMA init seeds its pointers from it).
#[link_section = ".dma_buffer"]
static RX_SCRATCH: DmaCell<RX_DMA_MIN> = DmaCell::new();
/// Buffer for the advertisement's CONNECT_IND window.
#[link_section = ".dma_buffer"]
static RX_ADV: DmaCell<RX_DMA_MIN> = DmaCell::new();
/// Buffer for connection-event RX.
#[link_section = ".dma_buffer"]
static RX_DATA: DmaCell<RX_DMA_MIN> = DmaCell::new();
/// Buffer for connection-event TX.
#[link_section = ".dma_buffer"]
static TX_DATA: DmaCell<MAX_PDU> = DmaCell::new();

fn raw_ticks() -> u32 {
    u32::MAX - hal::pac::SYSTICK.cntl().read().cntl()
}

struct Clock {
    ticks: Cell<ExtendingTicks>,
    rate: TickRate,
}

#[cfg(feature = "clock-bench")]
#[no_mangle]
pub static mut CLOCK_BENCH: [u32; 32] = [0; 32];

#[cfg(feature = "clock-bench")]
#[inline(never)]
fn measure_clock_cost(clock: &Clock) {
    for i in 0..16 {
        let baseline_start = raw_ticks();
        let baseline_end = raw_ticks();
        let start = raw_ticks();
        core::hint::black_box(clock.now_us());
        let end = raw_ticks();
        unsafe {
            let dest = core::ptr::addr_of_mut!(CLOCK_BENCH).cast::<u32>();
            dest.add(i * 2)
                .write_volatile(baseline_end.wrapping_sub(baseline_start));
            dest.add(i * 2 + 1).write_volatile(end.wrapping_sub(start));
        }
    }
}

impl Clock {
    fn start() -> Self {
        let hz = rcc::clocks().sysclk.0.max(1_000_000);
        Self {
            ticks: Cell::new(ExtendingTicks::new(raw_ticks())),
            rate: TickRate::new(hz).expect("nonzero sysclk"),
        }
    }
}

impl InstantUs for Clock {
    #[cfg_attr(
        all(target_arch = "riscv32", feature = "clock-ram-diag"),
        link_section = ".highcode"
    )]
    #[cfg_attr(
        any(feature = "clock-ram-diag", feature = "clock-bench"),
        inline(never)
    )]
    fn now_us(&self) -> u32 {
        let mut ticks = self.ticks.get();
        let total = ticks.sample(raw_ticks());
        self.ticks.set(ticks);
        self.rate.micros(total)
    }
    #[cfg_attr(
        all(target_arch = "riscv32", feature = "clock-ram-diag"),
        link_section = ".highcode"
    )]
    #[cfg_attr(feature = "clock-ram-diag", inline(never))]
    fn delay_us(&self, us: u32) {
        let start = self.now_us();
        while self.now_us().wrapping_sub(start) < us {
            core::hint::spin_loop();
        }
    }
}

/// DMA-visible buffers must stay inside `0x2000_4000..0x2000_8000`.
fn check_dma(ptr: usize, len: usize) {
    if !wchble::rf::family::ch573::CAPS.contains_dma(ptr, len) {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
}

/// P4 never advertises LE Encryption, so the AES engine must stay unreachable.
struct NoEncryption;

impl AesEngine for NoEncryption {
    fn encrypt_block(&mut self, _block: &mut [u8; 16]) -> Result<(), AesEngineError> {
        Err(AesEngineError::Timeout)
    }
}

/// Minimal Host: ATT/LE-signaling requests get explicit errors, no HCI bridge.
struct P4Host<'a> {
    clock: &'a Clock,
}

impl LinkHost for P4Host<'_> {
    type Aes = NoEncryption;

    fn local_features(&self) -> [u8; 8] {
        P3_FEATURES
    }
    fn new_aes(&mut self, _key: &[u8; 16]) -> NoEncryption {
        NoEncryption
    }
    fn fill_random(&mut self, out: &mut [u8]) {
        out.fill(0);
    }
    fn take_encryption_request(&mut self) -> Option<wchble::hci::runner::EnableEncryption> {
        None
    }
    fn take_connection_update(&mut self) -> Option<(u16, u16, u16, u16)> {
        None
    }

    fn stat_inc(&mut self, slot: usize) {
        inc(slot);
    }
    fn stat_put(&mut self, slot: usize, value: u32) {
        put(slot, value);
    }
    fn stat_get(&self, slot: usize) -> u32 {
        get(slot)
    }
    fn sec_inc(&mut self, _slot: usize) {}
    fn sec_put(&mut self, _slot: usize, _value: u32) {}

    fn trace(
        &mut self,
        _now_us: u32,
        _kind: u32,
        _event: u16,
        _channel: u8,
        _header: u8,
        _len: u8,
        _a: u32,
        _b: u32,
    ) {
        #[cfg(feature = "first-gate")]
        if _kind == 9 {
            unsafe {
                let slot = CI_COMPARE_COUNT.saturating_sub(1) as usize;
                if slot < 4 && FIRST_GATE[slot][0] == 0 {
                    FIRST_GATE[slot] = [
                        _now_us,
                        u32::from(_channel),
                        u32::from(_header),
                        u32::from(_len),
                        _a,
                        link_capture_reloads(),
                    ];
                }
            }
        }
        #[cfg(feature = "first-gate")]
        if _kind == 8 && _event == 0 {
            unsafe {
                let slot = CI_COMPARE_COUNT.saturating_sub(1) as usize;
                if slot < 4 && FIRST_GATE[slot][0] == 0 {
                    FIRST_GATE[slot] = [
                        _now_us,
                        u32::from(_channel),
                        0xffff_ffff,
                        _a.wrapping_sub(CI_COMPARE_US[slot]),
                        _b.wrapping_sub(CI_COMPARE_US[slot]),
                        link_capture_reloads(),
                    ];
                }
            }
        }
        #[cfg(feature = "ci-compare")]
        if _kind == 8 {
            unsafe {
                if CI_COMPARE_COUNT == 1 && CI_ARM_COUNT < 8 {
                    CI_ARM_TRACE[CI_ARM_COUNT as usize] = [
                        u32::from(_event),
                        u32::from(_channel),
                        _a.wrapping_sub(CI_COMPARE_US[0]),
                        _b.wrapping_sub(CI_COMPARE_US[0]),
                    ];
                    CI_ARM_COUNT += 1;
                }
            }
        }
        #[cfg(feature = "late-diag")]
        if _kind == 3 {
            // Slot indices are shared with `link` and read_stats.py.
            let late_count = get(19);
            // A count change indicates the immediately preceding TX was late.
            // This runs after the response deadline, not in its critical path.
            unsafe {
                if late_count != LATE_TRACE_COUNT {
                    let index = LATE_TRACE_COUNT as usize % 4;
                    LATE_TRACE[index] = [
                        u32::from(_event),
                        u32::from(_channel),
                        u32::from(_header),
                        u32::from(_len),
                        _b,
                        get(58),
                        get(59),
                        get(56),
                    ];
                    LATE_TRACE_COUNT = late_count;
                }
            }
        }
    }

    fn diag_acl_raw(&mut self, _llid: u8, _payload: &[u8], _ciphertext: bool) {}
    fn diag_acl_plain(&mut self, _llid: u8, _payload: &[u8]) {}
    fn diag_control_opcode(&mut self, _opcode: u8) {}
    fn note_bad_pdu(&mut self, _header: u8, _len: usize) {}
    fn note_rx_frame(&mut self, len: usize) {
        put(LAST_RX_LEN, len as u32);
    }
    fn note_rx_oversize(&mut self) {}
    fn note_start_req_queued(&mut self) {}
    fn note_start_rsp_queued(&mut self) {}
    fn diag_skipped_event(&mut self) {}

    fn can_receive_acl(&mut self, _llid: u8, len: usize) -> bool {
        len <= P3_PAYLOAD_LIMIT
    }
    fn receive_acl(&mut self, _llid: u8, _payload: &[u8]) -> bool {
        true
    }
    fn take_tx_acl(&mut self) -> Option<TxAcl> {
        None
    }
    fn ack_tx(&mut self, _tag: TxTag) -> bool {
        true
    }

    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    fn acl_reply(&mut self, llid: u8, payload: &[u8]) -> Option<AclReply> {
        if llid != 2 {
            return Some(AclReply::terminate(0x13));
        }
        put(LAST_TX_LEN, payload.len() as u32);
        let mut out = [0u8; P3_PAYLOAD_LIMIT];
        match upper::reply(payload, &mut out) {
            Ok(Some(len)) => AclReply::new(2, &out[..len]),
            Ok(None) => None,
            Err(()) => Some(AclReply::terminate(0x13)),
        }
    }
    fn rx_payload_limit(&self) -> usize {
        P3_PAYLOAD_LIMIT
    }
    fn rx_capture_timeout_us(&self) -> Option<u32> {
        Some(700)
    }
    fn rx_rearm_window_us(&self) -> Option<u32> {
        Some(500)
    }
    fn allows_feature_request(&self) -> bool {
        false
    }
    fn establishment_event_limit(&self) -> Option<u16> {
        Some(6)
    }

    fn is_connected(&self) -> bool {
        true
    }
    fn publish_connection(&mut self, _info: &mut ConnectionInfo) -> bool {
        true
    }
    fn disable_adv(&mut self) {}
    fn connection_closed(&mut self, _reason: u8) {}
    fn encryption_change(&mut self, _handle: u16, _status: u8, _enabled: u8) {}
    fn connection_updated(
        &mut self,
        _status: u8,
        _interval: u16,
        _latency: u16,
        _timeout: u16,
    ) -> bool {
        true
    }
    fn data_length_change(&mut self, _a: u16, _b: u16, _c: u16, _d: u16) -> bool {
        true
    }

    fn take_ltk_reply(&mut self) -> Option<LtkReply> {
        None
    }
    fn push_ltk_request(&mut self, _rand: [u8; 8], _ediv: u16) -> bool {
        false
    }
    fn take_data_length_request(&mut self) -> Option<(u16, u16)> {
        None
    }

    fn publish_x1(&mut self, _snapshot: &X1Snapshot) {}

    fn idle_gap(&mut self, _deadline: u32, until: u32) {
        while !reached(self.clock.now_us(), until) {
            core::hint::spin_loop();
        }
    }
    fn after_close(&mut self) {}
    fn on_reset(&mut self) {}
    fn on_disconnect_request(&mut self, _reason: u8) {}
    fn pre_iteration(&mut self) {}
    fn take_radio_request(&mut self) -> Option<RadioRequest> {
        None
    }
}

/// Connection events until the shared session closes or the run budget ends.
fn run_connection(
    radio: &mut Ch573Radio,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    params: ConnectParams,
    end: u32,
    finish: u32,
) -> Control {
    let began = clock.now_us();
    let mut host = P4Host { clock };
    put(CHSEL, u32::from(params.chsel));
    let mut session = Session::new(params, false, end, began, [0; 12], P3_FEATURES);
    put(FIRST_EVENT, session.event_start_us());
    put(STAGE, STAGE_CONNECTED);
    loop {
        // SAFETY: rx/tx are static cells; StopTimeout parks without reuse.
        match unsafe { link::step_budget(&mut session, &mut host, radio, clock, rx, tx, finish) } {
            Control::Continue => {}
            Control::Closed(reason) => {
                put(RECONNECTS, u32::from(reason));
                return Control::Closed(reason);
            }
            other => return other,
        }
    }
}

/// Fixed TX storage: the DMA may still read it after a failed stop.
#[cfg(feature = "tx-sweep")]
#[link_section = ".dma_buffer"]
static TXS_FRAME: DmaCell<8> = DmaCell::new();

/// Cross-chip control: transmit the six-AA sweep so the CH585 receiver can
/// replay the comparison with this board's TX path.
#[cfg(feature = "tx-sweep")]
fn run_tx_sweep(radio: &mut Ch573Radio, clock: &Clock, run_start: u32, run_end: u32) -> ! {
    let _ = radio.set_channel(7);
    let mut k = 0usize;
    put(STAGE, STAGE_ADV);
    while !reached(clock.now_us(), run_end) {
        radio.set_aa_crc(TXS_AAS[k].0, TXS_AAS[k].1);
        // Payload byte 2 carries the TX slot for the receiver's tag mask.
        // SAFETY: single-threaded use of fixed DMA storage; rewritten only
        // after the previous stop confirmed idle.
        let frame = unsafe { &mut *TXS_FRAME.0.get() };
        frame.0 = [0x07, 0x06, 0xa0 | k as u8, 0x09, 0x00, 0x00, 0x00, 0x00];
        let start = Some(clock.now_us().wrapping_add(500));
        let ok = unsafe { radio.tx_basic(clock, &frame.0, 0, start) }.is_ok();
        unsafe {
            TXS_SENT[k] += 1;
            if !ok {
                TXS_ERR[k] += 1;
            }
        }
        // The frame and TX DMA stay live until idle is confirmed.
        stop_or_park(radio, clock);
        k = (k + 1) % TXS_AAS.len();
        clock.delay_us(5_000);
    }
    finish(radio, clock, run_start)
}

/// Listen on channel 37 with the CH585 fake data transmitter's identity.
/// Isolates the data-channel AA/CRC/whitening path from connection timing.
#[cfg(feature = "data-gate")]
fn run_data_gate(
    radio: &mut Ch573Radio,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    run_start: u32,
    run_end: u32,
) -> ! {
    use wchble::ll::link::RxResult;

    let _ = radio.set_channel(7);
    unsafe {
        DATA_LOGN = 0;
        ALT_ANY = [0; 6];
        ALT_OK = [0; 6];
        ALT_WINS = [0; 6];
        ALT_SRC = [0; 6];
    }
    let mut host = P4Host { clock };
    let mut arm_times = [0u32; 2];
    let mut k = 0usize;
    put(STAGE, STAGE_ADV);
    while !reached(clock.now_us(), run_end) {
        radio.set_aa_crc(GATE_AAS[k].0, GATE_AAS[k].1);
        let now = clock.now_us();
        let end = now.wrapping_add(36_000);
        // Split the 36 ms slot into at most 30 ms hardware windows. This
        // keeps the countdown below 65536 half-us ticks; re-arming leaves a
        // gap, and a received frame ends the actual listen early.
        let result = loop {
            let now = clock.now_us();
            if reached(now, end) {
                break RxResult::Missed;
            }
            let until = now.wrapping_add(end.wrapping_sub(now).min(30_000));
            // SAFETY: rx is a static DMA buffer; Stopped parks without reuse.
            let result = unsafe {
                link::receive(radio, clock, &mut host, rx, until, end, 700, &mut arm_times)
            };
            if !matches!(result, RxResult::Missed) {
                break result;
            }
        };
        while (clock.now_us().wrapping_sub(end) as i32) < 0 {
            core::hint::spin_loop();
        }
        unsafe { ALT_WINS[k] += 1 };
        match result {
            RxResult::Packet(packet) => {
                gate_inc(GATE_ANY);
                unsafe {
                    ALT_ANY[k] += 1;
                    if packet.crc_ok {
                        ALT_OK[k] += 1;
                        // Payload byte 2 carries `0xa0 | tx_slot` (see the
                        // CH585 fake-data transmitter).
                        if rx.0.len() >= 3 {
                            ALT_SRC[k] |= 1 << (rx.0[2] & 0x07);
                        }
                    }
                    if (DATA_LOGN as usize) < DATA_LOG.len() {
                        let n = DATA_LOGN as usize;
                        DATA_LOG[n] = [
                            u32::from(rx.0[0]),
                            u32::from(packet.len as u8),
                            u32::from(packet.crc_ok) | ((k as u32) << 8),
                        ];
                        DATA_LOGN += 1;
                    }
                }
                put(LAST_RX_LEN, u32::from(packet.len as u8));
                put(LAST_HEADER, u32::from(rx.0[0]));
                if packet.crc_ok {
                    gate_inc(GATE_PACKETS);
                    // Exact fake-transmitter frame: [07 06 0c 09 00 00 00 00].
                    if packet.len == 8 && rx.0[..8] == [0x07, 0x06, 0x0c, 0x09, 0, 0, 0, 0] {
                        gate_inc(GATE_MATCH);
                    }
                }
            }
            RxResult::Stopped => park(),
            _ => stop_or_park(radio, clock),
        }
        k = (k + 1) % GATE_AAS.len();
    }
    finish(radio, clock, run_start)
}

/// Scan AA references while the CH585 transmits one fixed AA: a hit names the
/// value actually on air (or proves the receiver cannot match it at all).
#[cfg(feature = "aa-oracle")]
fn run_aa_oracle(
    radio: &mut Ch573Radio,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    run_start: u32,
    run_end: u32,
) -> ! {
    use wchble::ll::link::RxResult;

    let _ = radio.set_channel(7);
    unsafe {
        OR_WINS = [0; 47];
        OR_OK = [0; 47];
        OR_TAG = [0; 47];
    }
    let mut host = P4Host { clock };
    let mut arm_times = [0u32; 2];
    let mut k = 0usize;
    put(STAGE, STAGE_ADV);
    while !reached(clock.now_us(), run_end) {
        radio.set_aa_crc(ORACLE_AAS[k], ORACLE_CRC);
        let now = clock.now_us();
        // SAFETY: rx is a static DMA buffer; Stopped parks without reuse.
        let result = unsafe {
            link::receive(
                radio,
                clock,
                &mut host,
                rx,
                now.wrapping_add(10_000),
                now.wrapping_add(10_000),
                700,
                &mut arm_times,
            )
        };
        let end = now.wrapping_add(10_000);
        while (clock.now_us().wrapping_sub(end) as i32) < 0 {
            core::hint::spin_loop();
        }
        unsafe { OR_WINS[k] += 1 };
        match result {
            RxResult::Packet(packet) => {
                if packet.crc_ok {
                    unsafe {
                        OR_OK[k] += 1;
                        if rx.0.len() >= 3 {
                            OR_TAG[k] |= 1 << (rx.0[2] & 0x07);
                        }
                    }
                }
            }
            RxResult::Stopped => park(),
            _ => stop_or_park(radio, clock),
        }
        k = (k + 1) % ORACLE_AAS.len();
    }
    finish(radio, clock, run_start)
}

/// Passively receive a CH585 CONNECT_IND, then listen to its first data window.
#[cfg(feature = "peer-spy")]
fn run_peer_spy(
    radio: &mut Ch573Radio,
    clock: &Clock,
    adv_rx: &mut DmaBuf<RX_DMA_MIN>,
    data_rx: &mut DmaBuf<RX_DMA_MIN>,
    run_start: u32,
    run_end: u32,
) -> ! {
    use wchble::ll::conn::PeripheralConnection;
    use wchble::ll::link::RxResult;

    let mut host = P4Host { clock };
    let peer = [0x13, 0, 0, 0xee, 0xff, 0xc1];
    let mut previous_target_end = None;
    put(STAGE, STAGE_ADV);
    while !reached(clock.now_us(), run_end) {
        radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
        let _ = radio.set_channel(38);
        if unsafe { radio.rx_basic(clock, &mut adv_rx.0, 20_000) }.is_err() {
            stop_or_park(radio, clock);
            continue;
        }
        if let Some(end) = previous_target_end.take() {
            let rearm_us = clock.now_us().wrapping_sub(end);
            unsafe { SPY_DEBUG[7] = SPY_DEBUG[7].max(rearm_us) };
        }
        let deadline = clock.now_us().wrapping_add(10_000);
        let (len, crc_ok, done) = loop {
            match unsafe { radio.rx_poll() } {
                RxPoll::Done { len, crc_ok, .. } => {
                    break (usize::from(len) + 2, crc_ok, clock.now_us())
                }
                RxPoll::Timeout => break (0, false, 0),
                RxPoll::Armed if reached(clock.now_us(), deadline) => break (0, false, 0),
                RxPoll::Armed => {}
            }
        };
        stop_or_park(radio, clock);
        if len > 0 {
            unsafe {
                SPY_DEBUG[0] += 1;
                SPY_DEBUG[1] += u32::from(crc_ok);
                if len >= 8 && adv_rx.0[2..8] == peer {
                    SPY_DEBUG[2] += 1;
                    previous_target_end = Some(done);
                }
                if len == 36 && adv_rx.0[0] & 0x0f == 5 {
                    SPY_DEBUG[3] += 1;
                    if adv_rx.0[8..14] == peer {
                        SPY_DEBUG[4] += 1;
                        SPY_CI.copy_from_slice(&adv_rx.0[..36]);
                        SPY_DEBUG[5] = u32::from(crc_ok);
                    }
                }
            }
        }
        if len != 36 || adv_rx.0[0] & 0x0f != 5 {
            continue;
        }
        let Ok(params) = ConnectParams::parse(&adv_rx.0[..len], crc_ok, peer, true) else {
            unsafe { SPY_DEBUG[6] += 1 };
            continue;
        };
        unsafe { SPY_CI.copy_from_slice(&adv_rx.0[..36]) };
        let conn = PeripheralConnection::new(params, done, false);
        radio.set_aa_crc(params.access_addr, params.crc_init);
        let _ = radio.set_channel(conn.channel());
        let prepare = conn.rx_start_us().wrapping_sub(100);
        while !reached(clock.now_us(), prepare) {
            core::hint::spin_loop();
        }
        let before = link_capture_reloads();
        let mut arms = [0u32; 2];
        // SAFETY: data_rx is a static DMA buffer; Stopped is reported and
        // the loop calls finish() without re-arming.
        let outcome = unsafe {
            link::receive(
                radio,
                clock,
                &mut host,
                data_rx,
                conn.rx_complete_end_us(),
                conn.supervision_deadline_us(),
                700,
                &mut arms,
            )
        };
        let (result, len, end, crc, first) = match outcome {
            RxResult::Packet(packet) => (
                1,
                packet.len as u32,
                packet.end,
                u32::from(packet.crc_ok),
                u32::from(data_rx.0[0]),
            ),
            // No done bit: do not read the DMA buffer before stop is confirmed.
            RxResult::Missed => (2, 0, 0, 0, 0),
            RxResult::Stopped => (3, 0, 0, 0, 0),
        };
        unsafe {
            SPY_RESULT = [
                done,
                conn.rx_start_us(),
                conn.rx_complete_end_us(),
                u32::from(conn.channel()),
                arms[0],
                arms[1],
                result,
                len,
                first,
                crc,
                link_capture_reloads().wrapping_sub(before),
                end,
            ];
        }
        finish(radio, clock, run_start);
    }
    finish(radio, clock, run_start);
}

/// Build and flash the same image; `capture-gate` runs only the RX primitives.
#[cfg(feature = "capture-gate")]
fn run_capture_gate(
    radio: &mut Ch573Radio,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    run_start: u32,
    run_end: u32,
) -> ! {
    use wchble::ll::link::RxResult;

    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    let _ = radio.set_channel(37);
    let mut host = P4Host { clock };
    let mut arm_times = [0u32; 2];
    put(STAGE, STAGE_ADV);
    let mut sweep = 0usize;
    while !reached(clock.now_us(), run_end) {
        let now = clock.now_us();
        #[cfg(feature = "rx-sweep")]
        {
            // Retune and re-arm on each channel in turn: 20 ms per dwell.
            let ch = [37u8, 38, 39][sweep % 3];
            sweep += 1;
            let _ = radio.set_channel(ch);
            // SAFETY: rx is a static DMA buffer; Stopped parks without reuse.
            let result = unsafe {
                link::receive(
                    radio,
                    clock,
                    &mut host,
                    rx,
                    now.wrapping_add(20_000),
                    now.wrapping_add(20_000),
                    700,
                    &mut arm_times,
                )
            };
            match result {
                RxResult::Packet(packet) => {
                    put(LAST_RX_LEN, packet.len as u32);
                    if packet.crc_ok {
                        gate_inc(GATE_PACKETS);
                    }
                }
                RxResult::Stopped => park(),
                _ => stop_or_park(radio, clock),
            }
            continue;
        }
        #[cfg(not(feature = "rx-sweep"))]
        let reloads_before = link_capture_reloads();
        #[cfg(not(feature = "rx-sweep"))]
        // SAFETY: rx is a static DMA buffer; Stopped parks without reuse.
        let result = unsafe {
            link::receive(
                radio,
                clock,
                &mut host,
                rx,
                now.wrapping_add(2_000),
                now.wrapping_add(10_000),
                700,
                &mut arm_times,
            )
        };
        #[cfg(not(feature = "rx-sweep"))]
        match result {
            RxResult::Packet(packet) => {
                put(LAST_RX_LEN, packet.len as u32);
                if packet.crc_ok {
                    gate_inc(GATE_PACKETS);
                    // Record only the known CH585 peripheral, so unrelated
                    // nearby advertisers cannot consume the bounded trace.
                    if packet.len >= 8 && rx.0[2..8] == [0x13, 0, 0, 0xee, 0xff, 0xc1] {
                        unsafe {
                            let n = GATE_TRACE_COUNT as usize;
                            if n < 16 {
                                GATE_TRACE[n] = [
                                    packet.end,
                                    packet.len as u32,
                                    u32::from_le_bytes([rx.0[2], rx.0[3], rx.0[4], rx.0[5]]),
                                    u32::from(rx.0[6])
                                        | (u32::from(rx.0[7]) << 8)
                                        | (u32::from(rx.0[0]) << 16),
                                    link_capture_reloads().wrapping_sub(reloads_before),
                                ];
                                GATE_TRACE_COUNT += 1;
                            }
                        }
                    }
                }
            }
            RxResult::Stopped => park(),
            _ => {
                stop_or_park(radio, clock);
                clock.delay_us(1_000);
            }
        }
    }
    finish(radio, clock, run_start);
}

fn finish(radio: &mut Ch573Radio, clock: &Clock, run_start: u32) -> ! {
    if !radio.stop(clock) {
        put(STAGE, STAGE_STOP_FAIL);
        park();
    }
    put(STOP_MAX, link_stop_max_us());
    put(ARM_MAX, link_arm_max_us());
    // TX bit9 is a software-observed hardware event, not an air timestamp.
    // Only paired observations within a connection event contribute.
    if link_tx_rx_samples() != 0 {
        let tx_rx = link_tx_rx_max_ticks();
        let hz = rcc::clocks().sysclk.0.max(1_000_000);
        put(TXRX_MAX, tx_rx / (hz / 1_000_000).max(1));
    }
    put(RELOADS, link_capture_reloads());
    unsafe { LAG_TICKS = link_done_lag_ticks() };
    put(RUN_US, clock.now_us().wrapping_sub(run_start));
    unsafe {
        put(
            FINAL_CMD,
            wchble::rf::regs::read(wchble::rf::family::ch573::LLE_BASE, 0x00),
        );
        put(
            FINAL_MODE,
            wchble::rf::regs::read(wchble::rf::family::ch573::LLE_BASE, 0x50),
        );
    }
    #[cfg(feature = "stack-diag")]
    stack_watermark_finish();
    put(STAGE, STAGE_DONE);
    park();
}

#[entry]
fn main() -> ! {
    #[cfg(feature = "stack-diag")]
    stack_watermark_init();
    let _p = hal::init(rcc::Config::PLL_60MHZ.into());
    let clock = Clock::start();
    let hz = rcc::clocks().sysclk.0;

    #[cfg(feature = "clock-bench")]
    measure_clock_cost(&clock);

    for i in 0..64 {
        put(i, 0);
    }
    put(MAGIC, 0x5034_3733);
    put(VERSION, 1);
    put(STAGE, STAGE_INIT);
    put(RUN_SECONDS_STAT, RUN_SECONDS);
    put(CLOCK_HZ, hz);

    let mut adv = AdvState {
        enabled: true,
        own_addr: OWN_ADDR,
        random_addr: ADV_RANDOM,
        ..AdvState::default()
    };
    adv.set_adv_data(ADV_DATA.len() as u8, &ADV_DATA);
    let mut adv_buf = [0u8; 64];
    let Some(adv_len) = adv.build_adv_ind(&mut adv_buf) else {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    };
    let mut scan_rsp_buf = [0u8; 64];
    let Some(scan_rsp_len) = adv.build_scan_rsp(&mut scan_rsp_buf) else {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    };

    // SAFETY: single-threaded; the buffers are used only here.
    let scratch: &mut [u8] = unsafe { &mut (*RX_SCRATCH.0.get()).0 };
    let rx_adv: &mut DmaBuf<RX_DMA_MIN> = unsafe { &mut *RX_ADV.0.get() };
    let rx_data: &mut DmaBuf<RX_DMA_MIN> = unsafe { &mut *RX_DATA.0.get() };
    let tx_data: &mut DmaBuf<MAX_PDU> = unsafe { &mut *TX_DATA.0.get() };
    check_dma(scratch.as_ptr() as usize, scratch.len());
    check_dma(rx_adv.0.as_ptr() as usize, RX_DMA_MIN);
    check_dma(rx_data.0.as_ptr() as usize, RX_DMA_MIN);
    check_dma(tx_data.0.as_ptr() as usize, MAX_PDU);

    let mut radio: Ch573Radio = match new_radio_with_dma(scratch) {
        Ok(r) => r,
        Err(_) => {
            put(STAGE, STAGE_INIT_FAIL);
            park();
        }
    };
    if radio.init(&clock).is_err() {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);

    let run_start = clock.now_us();
    let run_end = run_start.wrapping_add(RUN_SECONDS.saturating_mul(1_000_000));

    #[cfg(feature = "peer-spy")]
    run_peer_spy(&mut radio, &clock, rx_adv, rx_data, run_start, run_end);

    #[cfg(feature = "capture-gate")]
    run_capture_gate(&mut radio, &clock, rx_data, run_start, run_end);

    #[cfg(feature = "data-gate")]
    run_data_gate(&mut radio, &clock, rx_data, run_start, run_end);

    #[cfg(feature = "tx-sweep")]
    run_tx_sweep(&mut radio, &clock, run_start, run_end);

    #[cfg(feature = "aa-oracle")]
    run_aa_oracle(&mut radio, &clock, rx_data, run_start, run_end);

    put(STAGE, STAGE_ADV);
    let mut channel_index = 0usize;
    // advDelay needs variation to avoid repeatedly missing a scanner's window.
    // This generator is only for advertising timing, not security or addresses.
    let mut adv_random = clock.now_us() | 1;
    while !reached(clock.now_us(), run_end) {
        let adv_start = clock.now_us();
        'adv: {
            let ch = CHANNELS[channel_index];
            channel_index = (channel_index + 1) % CHANNELS.len();
            if radio.set_channel(ch).is_err() {
                inc(ADV_TX_ERR);
                stop_or_park(&mut radio, &clock);
                clock.delay_us(STOP_DELAY_US);
                break 'adv;
            }
            // SAFETY: the counted listen ends before the buffers are reused.
            if unsafe {
                radio.tx_then_listen_counted(
                    &clock,
                    &adv_buf[..adv_len],
                    None,
                    &mut rx_adv.0[..],
                    ADV_LISTEN_HALF_US,
                )
            }
            .is_err()
            {
                inc(ADV_TX_ERR);
                stop_or_park(&mut radio, &clock);
                clock.delay_us(STOP_DELAY_US);
                break 'adv;
            }
            inc(ADV_TX);

            let armed = clock.now_us();
            let mut pdu = [0u8; 40];
            let mut pdu_len = 0usize;
            let mut done_us = armed;
            let mut crc_ok = false;
            loop {
                match unsafe { radio.rx_poll() } {
                    RxPoll::Armed => {
                        if clock.now_us().wrapping_sub(armed) >= ADV_WATCHDOG_US {
                            break;
                        }
                    }
                    RxPoll::Timeout => break,
                    RxPoll::Done {
                        len,
                        rssi: _,
                        crc_ok: ok,
                    } => {
                        done_us = clock.now_us();
                        unsafe { RX_DELAY_US = done_us.wrapping_sub(armed) };
                        let n = usize::from(len).saturating_add(2).min(pdu.len());
                        pdu[..n].copy_from_slice(&rx_adv.0[..n]);
                        pdu_len = n;
                        crc_ok = ok;
                        break;
                    }
                }
            }
            // The polling path consumes the frame; stop before touching DMA again.
            stop_or_park(&mut radio, &clock);
            // No settle delay here: it would eat the first-event window when
            // the Central picks a small WinOffset. Non-connect paths delay
            // just before returning to advertising.
            if pdu_len == 0 {
                clock.delay_us(STOP_DELAY_US);
                break 'adv;
            }
            inc(ADV_LISTEN);
            if !crc_ok {
                inc(ADV_CRC_ERR);
                clock.delay_us(STOP_DELAY_US);
                break 'adv;
            }
            if pdu[0] & 0x0f == 3 {
                unsafe { SCAN_DIAG[0] += 1 };
            }
            if pdu[0] & 0x0f == 3 && adv.validate_scan_req(&pdu[..pdu_len], crc_ok) {
                unsafe { SCAN_DIAG[1] += 1 };
                // A connectable legacy advertisement is also scannable.
                // This path includes a stop and PDU validation before TX;
                // calibrate its offset independently of the P3b example.
                let result = unsafe {
                    radio.tx_basic(
                        &clock,
                        &scan_rsp_buf[..scan_rsp_len],
                        0,
                        Some(done_us.wrapping_add(if cfg!(feature = "first-gate") {
                            104
                        } else {
                            111
                        })),
                    )
                };
                unsafe {
                    match result {
                        Ok(()) => SCAN_DIAG[2] += 1,
                        Err(wchble::Error::Late) => SCAN_DIAG[3] += 1,
                        Err(_) => SCAN_DIAG[4] += 1,
                    }
                }
                stop_or_park(&mut radio, &clock);
                clock.delay_us(STOP_DELAY_US);
                break 'adv;
            }
            if pdu[0] & 0x0f != 5 {
                clock.delay_us(STOP_DELAY_US);
                break 'adv;
            }
            inc(CONN_SEEN);
            let params = match ConnectParams::parse(
                &pdu[..pdu_len],
                crc_ok,
                adv.own_addr,
                adv.random_addr,
            ) {
                Ok(params) => params,
                Err(_) => {
                    inc(CONN_REJECTED);
                    clock.delay_us(STOP_DELAY_US);
                    break 'adv;
                }
            };
            inc(CONN_ACCEPTED);
            #[cfg(feature = "ci-compare")]
            unsafe {
                let slot = CI_COMPARE_COUNT as usize;
                if slot < 4 {
                    CI_COMPARE[slot].copy_from_slice(&pdu[..36]);
                    CI_COMPARE_US[slot] = done_us;
                }
                CI_COMPARE_COUNT = CI_COMPARE_COUNT.saturating_add(1);
            }
            unsafe {
                let hz = rcc::clocks().sysclk.0.max(1_000_000);
                TX_ARM_US = tx_exit_ticks().wrapping_sub(arm_end_ticks()) / (hz / 1_000_000).max(1);
            }
            unsafe {
                CI_DIAG = u32::from(params.hop)
                    | (u32::from(params.win_offset) << 8)
                    | (u32::from(params.win_size) << 24);
                CI_TAIL = u32::from_le_bytes([pdu[32], pdu[33], pdu[34], pdu[35]]);
                let mut raw = [0u8; 40];
                raw[..pdu_len].copy_from_slice(&pdu[..pdu_len]);
                CI_RAW = raw;
            }
            put(LAST_INTERVAL, u32::from(params.interval));
            put(LAST_TIMEOUT, u32::from(params.timeout));
            put(CONN_END, done_us);
            radio.set_aa_crc(params.access_addr, params.crc_init);
            #[cfg(feature = "rx-probe")]
            {
                probe::first_event(
                    &mut radio,
                    &clock,
                    &mut P4Host { clock: &clock },
                    rx_data,
                    params,
                    done_us,
                );
                // Restore the advertising identity before the next ADV.
                radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
                put(STAGE, STAGE_ADV);
                clock.delay_us(STOP_DELAY_US);
                break 'adv;
            }
            #[cfg(feature = "deaf-gate")]
            {
                deaf::after(
                    &mut radio,
                    &clock,
                    &mut P4Host { clock: &clock },
                    rx_data,
                    done_us,
                );
                radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
                put(STAGE, STAGE_ADV);
                clock.delay_us(STOP_DELAY_US);
                break 'adv;
            }
            #[cfg(feature = "blind-tx")]
            {
                blind::first_event(
                    &mut radio,
                    &clock,
                    &mut P4Host { clock: &clock },
                    rx_data,
                    params,
                    done_us,
                );
                radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
                put(STAGE, STAGE_ADV);
                clock.delay_us(STOP_DELAY_US);
                break 'adv;
            }
            #[cfg(all(
                not(feature = "rx-probe"),
                not(feature = "blind-tx"),
                not(feature = "deaf-gate")
            ))]
            {
                let first_before = get(FIRST_ANCHOR);
                let events_before = get(EVENTS);
                let outcome = run_connection(
                    &mut radio, &clock, rx_data, tx_data, params, done_us, run_end,
                );
                unsafe {
                    let slot = (CI_LOG_N as usize) % CI_LOG_CAP;
                    let first = u32::from(get(FIRST_ANCHOR) != first_before);
                    CI_LOG[slot] = u32::from(params.win_offset)
                        | (u32::from(params.hop) << 8)
                        | (u32::from(params.win_size) << 16)
                        | (first << 24);
                    CI_LOG_EVENTS[slot] = get(EVENTS).wrapping_sub(events_before);
                    CI_AAS[slot] = params.access_addr;
                    CI_CH[slot] = u32::from(ch);
                    CI_LOG_N = CI_LOG_N.wrapping_add(1);
                }
                match outcome {
                    Control::Finish => finish(&mut radio, &clock, run_start),
                    Control::StopTimeout => {
                        put(STAGE, STAGE_STOP_FAIL);
                        park();
                    }
                    _ => {
                        radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
                        put(STAGE, STAGE_ADV);
                        clock.delay_us(STOP_DELAY_US);
                    }
                }
            }
        }
        // Space advertisements to the interval; the listen window sits inside it.
        adv_random ^= adv_random << 13;
        adv_random ^= adv_random >> 17;
        adv_random ^= adv_random << 5;
        let deadline = adv_start.wrapping_add(ADV_INTERVAL_US + adv_random % 10_001);
        while !reached(clock.now_us(), deadline) {
            core::hint::spin_loop();
        }
    }
    finish(&mut radio, &clock, run_start);
}
