//! One passive or initiating scan window on the CH592.
#[cfg(test)]
use crate as wchble;
use wchble::ll::conn::ConnectParams;
use wchble::ll::link::{receive_advertising, LinkHost, RxResult};
use wchble::ll::scan::{Pdu, PduType};
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::{LinkRadio, Response};
use wchble::time::InstantUs;

pub enum Outcome<'a> {
    Idle,
    Report(Pdu<'a>, i8),
    Submitted {
        end: u32,
        confirmed: bool,
        elapsed: u32,
    },
    Late,
    Rejected,
    StopFailed,
}

/// # Safety
/// Keep both static DMA allocations in place until stop. Park on StopFailed.
pub unsafe fn window<'a>(
    radio: &mut impl LinkRadio,
    clock: &impl InstantUs,
    host: &mut impl LinkHost,
    rx: &'a mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    target: Option<(&ConnectParams, ([u8; 6], bool))>,
    until: u32,
) -> Outcome<'a> {
    // The previous event on either link may have overwritten TX. Rebuild
    // before RX, outside T_IFS, without changing the pending LL parameters.
    if let Some((params, (own, random))) = target {
        if params.build_connect_ind(&mut tx.0, own, random) != Some(36) {
            return Outcome::Rejected;
        }
    }
    if clock.now_us().wrapping_sub(until) as i32 >= 0 {
        return Outcome::Idle;
    }
    let result = unsafe {
        receive_advertising(
            radio,
            clock,
            host,
            rx,
            until,
            until.wrapping_add(500),
            500,
            &mut [0; 2],
        )
    };
    let frame = match result {
        RxResult::Missed => return Outcome::Idle,
        RxResult::Stopped => return Outcome::StopFailed,
        RxResult::Packet(frame) => frame,
    };
    let packet = Pdu::parse(&rx.0[..frame.len], frame.crc_ok).filter(|_| frame.air_len <= 37);
    let outcome = match (packet, target) {
        (Some(packet), None) => Outcome::Report(packet, radio.rssi()),
        (Some(packet), Some((peer, _)))
            if packet.pdu_type() == PduType::AdvInd
                && packet.tx_add() == peer.peer_random
                && packet.adv_a() == Some(&peer.peer_addr) =>
        {
            // SAFETY: the caller keeps both buffers until the stop below.
            let result = unsafe { radio.respond(clock, &tx.0[..36], frame.end) };
            let done = clock.now_us();
            let elapsed = done.wrapping_sub(frame.end);
            match result {
                Ok(Response::Completed) => Outcome::Submitted {
                    end: done,
                    confirmed: true,
                    elapsed,
                },
                Ok(Response::Unconfirmed) => {
                    // T_IFS + LE 1M airtime (34 payload octets). An early
                    // return after the trigger must not truncate a live TX.
                    const END_US: u32 = 150 + 80 + 8 * 34;
                    if elapsed < END_US + 8 {
                        clock.delay_us(END_US + 8 - elapsed);
                    }
                    Outcome::Submitted {
                        end: frame.end.wrapping_add(END_US),
                        confirmed: false,
                        elapsed,
                    }
                }
                Err(wchble::Error::Late) => Outcome::Late,
                Err(_) => Outcome::Rejected,
            }
        }
        _ => Outcome::Idle,
    };
    if radio.stop(clock) {
        outcome
    } else {
        Outcome::StopFailed
    }
}
