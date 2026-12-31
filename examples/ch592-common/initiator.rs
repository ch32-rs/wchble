use super::central::{self, count, put, stat, Clock, Dma, Initiator};
use super::initiate::{self, Outcome};
use ch5xx_hal as hal;
use wchble::hci::SoftRunner;
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
#[cfg(not(feature = "cp"))]
use wchble::time::InstantUs;
#[path = "startup.rs"]
mod startup;
use wchble::hci::link::RunnerHost;
use wchble::rf::Backend;

pub(super) const LOCAL: [u8; 6] = [0x92, 0, 0, 0xee, 0xff, 0xc2];
pub(super) static mut DMA: core::mem::MaybeUninit<Dma> = core::mem::MaybeUninit::uninit();

#[cfg(not(ch592_hogp))]
pub(super) fn init_board() {
    unsafe { startup::startup() };
    drop(hal::init(
        hal::rcc::Config::hse_nearest(hal::time::Hertz(60_000_000)).into(),
    ));
}

#[cfg(ch592_hogp)]
pub(super) fn init_board() -> hal::Peri<'static, hal::peripherals::ADC> {
    unsafe { startup::startup() };
    hal::init(hal::rcc::Config::hse_nearest(hal::time::Hertz(60_000_000)).into()).ADC
}

pub(super) fn ticks() -> u32 {
    hal::pac::SYSTICK.cntl().read().cntl()
}

// Keep the engine primed until CONNECT_IND, including on channels 37..39.
#[inline(never)]
pub(super) fn scan(
    radio: &mut Backend,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    soft: &mut SoftRunner,
    init: Option<&Initiator>,
    #[cfg(feature = "cp")] until: u32,
) -> Option<u32> {
    #[cfg(not(feature = "cp"))]
    let until = clock.now_us().wrapping_add(15_000);
    // SAFETY: the RF task owns static DMA and parks on a failed stop.
    let outcome = unsafe {
        initiate::window(
            radio,
            clock,
            &mut RunnerHost::new(soft, central::Extras),
            rx,
            tx,
            init.map(|i| (&i.params, i.own)),
            until,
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
