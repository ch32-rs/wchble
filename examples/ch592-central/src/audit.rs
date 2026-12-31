//! Keep the first response windows, even when supervision follows many retries.
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

const LINKS: usize = super::central::CYCLES as usize;
const WINDOWS: usize = 4;
const WORDS: usize = 1 + WINDOWS * 4;

#[no_mangle]
static TERM_LOG: [[AtomicU32; WORDS]; LINKS] =
    [const { [const { AtomicU32::new(0) }; WORDS] }; LINKS];

pub fn record(cycle: u32, now: u32, event: u16, channel: u8, tx: u8, delay: u32, status: u32) {
    let Some(row) = TERM_LOG.get(cycle as usize) else {
        return;
    };
    let n = row[0].fetch_add(1, Relaxed) as usize;
    if n < WINDOWS {
        let start = 1 + 4 * n;
        let key = u32::from(event) | (u32::from(channel) << 16) | (u32::from(tx) << 24);
        for (dst, value) in row[start..].iter().zip([now, key, delay, status]) {
            dst.store(value, Relaxed);
        }
    }
}
