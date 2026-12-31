//! Exercise the normal bounded stop on armed hardware, before starting HCI.
use super::{stat, stat_add, Clock, DmaBuf, InstantUs, StaticCell, RX_DMA_MIN};
use wchble::rf::{family::ch592::LLE_BASE, regs, LinkRadio, PhyMode};

static RX: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();

pub fn run(radio: &mut impl LinkRadio, clock: &Clock) {
    let rx = RX.init(DmaBuf::zeroed());
    for phy in [PhyMode::Rate2m, PhyMode::Rate1m] {
        radio.set_phy(phy, phy);
        for n in 0..8192 {
            radio.set_channel(37 + (n % 3) as u8).unwrap();
            radio.clear_rx_status();
            // SAFETY: the RX buffer is static. Neither the radio nor the
            // buffer moves or is reused until a confirmed stop.
            let armed = unsafe { radio.rx_basic(clock, &mut rx.0, 512) }.is_ok();
            // Straddle the 256 us RX window, including immediate shutdown.
            clock.delay_us(n % 320);
            // SAFETY: same read-only command sample as the backend, before shut.
            let cmd = unsafe { regs::read(LLE_BASE, regs::lle::CMD) };
            let start = clock.now_us();
            if !radio.stop(clock) {
                stat(0, 5);
                loop {
                    core::hint::spin_loop();
                }
            }
            let elapsed = clock.now_us().wrapping_sub(start);
            assert!(armed);
            stat_add(45);
            if cmd & 3 != 0 {
                stat_add(46);
            }
            super::P5STATS[47].fetch_max(elapsed, super::Ordering::Relaxed);
        }
    }
}
