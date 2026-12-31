//! Resolve the armed scanner window before the caller reuses DMA.
#[cfg(test)]
use crate as wchble;
use wchble::{rf::LinkRadio, time::InstantUs};
const POST_CAPTURE_US: u32 = 2_500;

pub struct RxWindow {
    pub completed: bool,
    pub crc_ok: bool,
    pub rssi: i8,
    /// Clock reading at the BB capture of the packet start (0 = no capture).
    pub captured_at: u32,
}

/// Return None only when stop failed. The RF owner must then park.
#[inline(always)]
pub fn finish(
    radio: &mut impl LinkRadio,
    clock: &impl InstantUs,
    wait_us: u32,
) -> Option<RxWindow> {
    let armed = clock.now_us();
    let mut capture_at = 0u32;
    let mut completed = false;
    let mut crc_ok = false;
    loop {
        let st = radio.rx_state();
        if st.done {
            completed = true;
            crc_ok = st.crc_ok;
            break;
        }
        let now = clock.now_us();
        if capture_at == 0 && st.captured {
            // Extend the window to a full-PDU budget for the packet that just
            // started; without this, a late capture would be cut short.
            radio.note_capture(now);
            capture_at = now;
        }
        let expired = if capture_at != 0 {
            now.wrapping_sub(capture_at) >= POST_CAPTURE_US
        } else {
            now.wrapping_sub(armed) >= wait_us
        };
        if expired {
            break;
        }
    }
    let rssi = radio.rssi();
    let idle = if completed {
        // Copy the CH582 scratch frame before stop discards its destination.
        radio.finish_rx(clock, false)
    } else {
        radio.stop(clock)
    };
    idle.then_some(RxWindow {
        completed,
        crc_ok,
        rssi,
        captured_at: capture_at,
    })
}
