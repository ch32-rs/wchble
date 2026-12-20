//! Minimal embassy-time driver for the cooperative Host poll.
//!
//! Trouble's SMP uses `embassy_time::Timer` for pairing timeouts. This
//! firmware never sleeps: the main loop polls the Host frequently and the
//! radio events last at most one connection interval. The driver therefore
//! publishes a monotonically advanced microsecond timestamp each time the
//! loop reaches a poll boundary and treats `schedule_wake` as a no-op; a timer
//! fires on the next poll after its deadline (sub-millisecond in practice).
//!
//! Ticks are microseconds (`embassy-time/tick-hz-1_000_000`). The finite run
//! budget is far below the 32-bit wrap (71 minutes).

use core::cell::Cell;
use core::task::Waker;

use critical_section::Mutex;
use embassy_time_driver::Driver;

// A Mutex avoids portable-atomic's 64-bit fallback lock table, which costs
// 4 KiB of V208's 64 KiB SRAM.
static NOW_US: Mutex<Cell<u64>> = Mutex::new(Cell::new(0));

/// Publish `now_us`; later polls only ever move forward.
pub fn advance(now_us: u32) {
    let now = u64::from(now_us);
    critical_section::with(|cs| {
        let slot = NOW_US.borrow(cs);
        if now > slot.get() {
            slot.set(now);
        }
    });
}

struct SoftDriver;

impl Driver for SoftDriver {
    fn now(&self) -> u64 {
        critical_section::with(|cs| NOW_US.borrow(cs).get())
    }

    fn schedule_wake(&self, _at: u64, _waker: &Waker) {
        // The main loop polls the Host on a fixed cadence; no alarm is used.
    }
}

embassy_time_driver::time_driver_impl!(static DRIVER: SoftDriver = SoftDriver);
