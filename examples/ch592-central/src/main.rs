//! Single-link CH592 Central with a Trouble GATT client.
#![no_std]
#![no_main]

#[path = "../../ch58x-common/central.rs"]
mod central;
mod initiate;
use central::{count, put, stat, Clock, Dma, Initiator};
use ch5xx_hal as hal;
use initiate::Outcome;
use wchble::hci::SoftRunner;
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::time::InstantUs;
#[path = "../../ch592-common/startup.rs"]
mod startup;
use wchble::hci::link::RunnerHost;
use wchble::rf::Backend;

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
    // SAFETY: the RF task owns static DMA and parks on a failed stop.
    let outcome = unsafe {
        initiate::window(
            radio,
            clock,
            &mut RunnerHost::new(soft, central::Extras),
            rx,
            tx,
            init.map(|i| &i.params),
        )
    };
    match outcome {
        Outcome::Idle => return None,
        Outcome::StopFailed => central::fail(30),
        Outcome::Report(packet, rssi) => {
            if soft.push_adv_report(&packet, rssi) {
                count(stat::QUEUED);
            }
            return None;
        }
        Outcome::Late => count(stat::LATE),
        Outcome::Rejected => count(stat::RADIO_ERRORS),
        Outcome::Submitted {
            end,
            confirmed,
            elapsed,
        } => {
            count(stat::ATTEMPTS);
            count(if confirmed {
                stat::SENT
            } else {
                stat::UNCONFIRMED
            });
            put(stat::TX_END_US, elapsed);
            return Some(end);
        }
    }
    count(stat::ATTEMPTS);
    None
}
