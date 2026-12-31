//! Single-link CH573 Central with a Trouble GATT client.
#![no_std]
#![no_main]

#[path = "../../ch58x-common/central.rs"]
mod central;
use central::reached;
use central::{count, put, stat, stop, Clock, Dma, Initiator};
use ch5xx_hal as hal;
use wchble::hci::SoftRunner;
use wchble::ll::scan::{Pdu, PduType};
use wchble::rf::family::ch573::{Ch573Radio, RxPoll};
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::{LinkRadio, Radio};
use wchble::time::InstantUs;

const LOCAL: [u8; 6] = [0x76, 0, 0, 0xee, 0xff, 0xc2];
fn init_board() {
    drop(hal::init(hal::rcc::Config::PLL_60MHZ.into()));
}
#[link_section = ".dma_buffer"]
static mut DMA: core::mem::MaybeUninit<Dma> = core::mem::MaybeUninit::uninit();
fn ticks() -> u32 {
    !hal::pac::SYSTICK.cntl().read().cntl()
}

#[link_section = ".highcode"]
#[inline(never)]
fn timestamp(radio: &mut Ch573Radio, clock: &Clock, limit: u32) -> u32 {
    loop {
        let done = radio.rx_state().done;
        let t = clock.now_us();
        if done || reached(t, limit) {
            return t;
        }
    }
}

// One passive scan window, or an initiating window with a prepared
// CONNECT_IND. Stop confirms ownership before inspecting or reusing DMA.
#[inline(never)]
fn scan(
    radio: &mut Ch573Radio,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    soft: &mut SoftRunner,
    init: Option<&Initiator>,
) -> Option<u32> {
    if let Some(i) = init {
        let (own, random) = i.own;
        if i.params.build_connect_ind(&mut tx.0, own, random) != Some(36) {
            central::fail(32)
        }
    }
    radio.clear_rx_status();
    let limit = clock.now_us().wrapping_add(15_000);
    // SAFETY: static buffers, single RF owner. A failed stop parks forever.
    if unsafe { radio.rx_basic(clock, &mut rx.0, 30_000) }.is_err() {
        stop(radio, clock);
        count(stat::RADIO_ERRORS);
        return None;
    }
    let mut stamp = None;
    let mut hit = None;
    while !reached(clock.now_us(), limit) {
        // SAFETY: only this task polls the window armed above.
        match unsafe { radio.rx_poll() } {
            RxPoll::Armed if radio.rx_payload_reloaded() => {
                stamp = Some(timestamp(radio, clock, limit))
            }
            RxPoll::Armed => {}
            RxPoll::Done { len, crc_ok, rssi } => {
                if crc_ok {
                    hit = Some((
                        usize::from(len) + 2,
                        stamp.unwrap_or_else(|| clock.now_us()),
                        rssi,
                    ))
                }
                break;
            }
            RxPoll::Timeout => break,
        }
    }
    stop(radio, clock);
    let (len, end, rssi) = hit?;
    let packet = Pdu::parse(&rx.0[..len], true)?;
    if let Some(i) = init {
        if packet.pdu_type() == PduType::AdvInd
            && packet.tx_add() == i.params.peer_random
            && packet.adv_a() == Some(&i.params.peer_addr)
        {
            // Schedule 30 us early to account for CH573 TX startup.
            // SAFETY: tx is static and the previous window is stopped.
            let result =
                unsafe { radio.tx_basic(clock, &tx.0[..36], 0, Some(end.wrapping_add(120))) };
            let done = clock.now_us();
            stop(radio, clock);
            count(stat::ATTEMPTS);
            put(stat::TX_END_US, done.wrapping_sub(end));
            match result {
                Ok(()) => {
                    count(stat::SENT);
                    return Some(done);
                }
                Err(wchble::Error::Late) => count(stat::LATE),
                Err(_) => count(stat::RADIO_ERRORS),
            }
        }
    } else if soft.push_adv_report(&packet, rssi) {
        count(stat::QUEUED)
    }
    None
}
