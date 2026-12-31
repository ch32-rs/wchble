//! Single-link CH592 Central with a Trouble GATT client.
#![no_std]
#![no_main]

#[path = "../../ch58x-common/central.rs"]
mod central;
use central::{count, put, stat, stop, Clock, Dma, Initiator};
use ch5xx_hal as hal;
use wchble::hci::SoftRunner;
use wchble::ll::scan::{Pdu, PduType};
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::{LinkRadio, Radio};
use wchble::time::InstantUs;
#[path = "../../ch592-common/startup.rs"]
mod startup;
use wchble::hci::link::RunnerHost;
use wchble::ll::link::{receive_advertising, RxResult};
use wchble::rf::{Backend, Response};

const LOCAL: [u8; 6] = [0x92, 0, 0, 0xee, 0xff, 0xc2];
static mut DMA: core::mem::MaybeUninit<Dma> = core::mem::MaybeUninit::uninit();

fn init_board() {
    unsafe { startup::startup() };
    drop(hal::init(
        hal::rcc::Config::hse_nearest(hal::time::Hertz(60_000_000)).into(),
    ));
}

fn ticks() -> u32 {
    hal::pac::SYSTICK.cntl().read().cntl()
}

// Keep the engine primed until CONNECT_IND, including on channels 37..39.
#[inline(never)]
fn scan(
    radio: &mut Backend,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &DmaBuf<MAX_PDU>,
    soft: &mut SoftRunner,
    init: Option<&Initiator>,
) -> Option<u32> {
    let until = clock.now_us().wrapping_add(15_000);
    // SAFETY: the sole RF task owns static DMA. No reuse after a failed stop.
    let result = unsafe {
        receive_advertising(
            radio,
            clock,
            &mut RunnerHost::new(soft, central::Extras),
            rx,
            until,
            until.wrapping_add(500),
            500,
            &mut [0; 2],
        )
    };
    let frame = match result {
        RxResult::Missed => return None,
        RxResult::Stopped => central::fail(30),
        RxResult::Packet(frame) => frame,
    };
    let mut connected = None;
    if let Some(packet) =
        Pdu::parse(&rx.0[..frame.len], frame.crc_ok).filter(|_| frame.air_len <= 37)
    {
        if let Some(i) = init {
            if packet.pdu_type() == PduType::AdvInd
                && packet.tx_add() == i.params.peer_random
                && packet.adv_a() == Some(&i.params.peer_addr)
            {
                // SAFETY: both buffers remain live and untouched until stop.
                let result = unsafe { radio.respond(clock, &tx.0[..36], frame.end) };
                let done = clock.now_us();
                count(stat::ATTEMPTS);
                put(stat::TX_END_US, done.wrapping_sub(frame.end));
                match result {
                    Ok(Response::Completed) => {
                        count(stat::SENT);
                        connected = Some(done);
                    }
                    Err(wchble::Error::Late) => count(stat::LATE),
                    _ => count(stat::RADIO_ERRORS),
                }
            }
        } else if soft.push_adv_report(&packet, radio.rssi()) {
            count(stat::QUEUED)
        }
    }
    stop(radio, clock);
    connected
}
