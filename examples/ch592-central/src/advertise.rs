//! Legacy advertising before the first inbound connection.
#[cfg(test)]
use crate as wchble;
use core::sync::atomic::{AtomicU32, Ordering};
use wchble::hci::link::{LinkExtras, RunnerHost};
use wchble::hci::SoftRunner;
use wchble::ll::conn::ConnectParams;
use wchble::ll::link::{receive_advertising, RxResult};
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::{LinkRadio, Response};
use wchble::time::InstantUs;

#[repr(C)]
#[derive(Default)]
pub struct Stats {
    pub late: AtomicU32,
    pub errors: AtomicU32,
    pub unconfirmed: AtomicU32,
}

impl Stats {
    pub const fn new() -> Self {
        Self {
            late: AtomicU32::new(0),
            errors: AtomicU32::new(0),
            unconfirmed: AtomicU32::new(0),
        }
    }

    fn error(&self, err: wchble::Error) {
        let counter = match err {
            wchble::Error::Late => &self.late,
            _ => &self.errors,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn clean(&self) -> bool {
        self.late.load(Ordering::Relaxed) == 0
            && self.errors.load(Ordering::Relaxed) == 0
            && self.unconfirmed.load(Ordering::Relaxed) == 0
    }
}

pub struct Advertiser<'a, R, C> {
    pub radio: &'a mut R,
    pub clock: &'a C,
    pub rx: &'a mut DmaBuf<RX_DMA_MIN>,
    pub tx: &'a mut DmaBuf<MAX_PDU>,
    pub stats: &'a Stats,
}

#[derive(Debug)]
pub struct StopFailed;
type Outcome = Result<Option<(ConnectParams, u32)>, StopFailed>;

impl<R: LinkRadio, C: InstantUs> Advertiser<'_, R, C> {
    // Keep event temporaries out of the controller poll frame.
    /// # Safety
    /// Keep both DMA allocations in place through stop. Park on StopFailed.
    #[inline(never)]
    pub unsafe fn event<E: LinkExtras>(
        &mut self,
        soft: &mut SoftRunner,
        now: u32,
        next: &mut u32,
        random: impl FnOnce(&mut SoftRunner) -> u32,
        extras: impl Fn() -> E,
    ) -> Outcome {
        if !soft.adv_enabled() || (now.wrapping_sub(*next) as i32) < 0 {
            return Ok(None);
        }
        // One advDelay for the entire event, anchored before the first TX.
        let rand = random(soft) as u16;
        *next = now.wrapping_add(soft.ll.adv.event_interval_us(rand));
        for ch in 37..=39 {
            if soft.ll.adv.channel_map & (1 << (ch - 37)) != 0 {
                // SAFETY: StopFailed ends the event before any DMA reuse.
                if let Some(conn) = unsafe { self.channel(soft, ch, extras())? } {
                    return Ok(Some(conn));
                }
            }
        }
        Ok(None)
    }

    #[inline(never)]
    unsafe fn channel(
        &mut self,
        soft: &mut SoftRunner,
        ch: u8,
        extras: impl LinkExtras,
    ) -> Outcome {
        let radio = &mut *self.radio;
        let clock = self.clock;
        let (rx, tx) = (&mut *self.rx, &mut *self.tx);
        let len = soft.build_adv_pdu(&mut tx.0).unwrap();
        radio.set_channel(ch).unwrap();
        radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
        // SAFETY: exclusive RF ownership until confirmed idle.
        if let Err(err) = unsafe { radio.tx_basic(clock, &tx.0[..len], 10_000, None) } {
            self.stats.error(err);
            return radio.stop(clock).then_some(None).ok_or(StopFailed);
        }
        let until = clock.now_us().wrapping_add(600);
        // SAFETY: on a primed response path we stop before reusing either buffer.
        let outcome = unsafe {
            receive_advertising(
                radio,
                clock,
                &mut RunnerHost::new(soft, extras),
                rx,
                until,
                until.wrapping_add(700),
                700,
                &mut [0; 2],
            )
        };
        let frame = match outcome {
            RxResult::Stopped => return Err(StopFailed),
            RxResult::Missed => return Ok(None),
            RxResult::Packet(frame) => frame,
        };
        let pdu = &rx.0[..frame.len];
        if soft.ll.adv.validate_scan_req(pdu, frame.crc_ok)
            && soft.scan_request_allowed(pdu[2..8].try_into().unwrap(), pdu[0] & 0x40 != 0)
        {
            if let Some(n) = soft.ll.adv.build_scan_rsp(&mut tx.0) {
                // SAFETY: the completed advertising TX no longer owns tx.
                match unsafe { radio.respond(clock, &tx.0[..n], frame.end) } {
                    Ok(Response::Completed) => {}
                    Ok(Response::Unconfirmed) => {
                        // Let a submitted LE 1M response finish before stopping.
                        let air_end = 150 + 80 + 8 * (n as u32 - 2) + 8;
                        clock.delay_us(
                            air_end.saturating_sub(clock.now_us().wrapping_sub(frame.end)),
                        );
                        self.stats.unconfirmed.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(err) => self.stats.error(err),
                }
            }
        }
        if !radio.stop(clock) {
            return Err(StopFailed);
        }
        let Ok(params) = ConnectParams::parse(
            pdu,
            frame.crc_ok,
            soft.ll.adv.own_addr,
            soft.ll.adv.random_addr,
        ) else {
            return Ok(None);
        };
        Ok(soft
            .admit_connection(params.peer_addr, params.peer_random)
            .then_some((params, frame.end)))
    }
}
