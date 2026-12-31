//! One table slot that holds either role (X3.5 CP).
//!
//! `LinkTable` is a single-type table, so the CP fixture stores this enum and
//! uses that engine’s window with board-specific radio switching margins.

use crate::crypto::engine::AesEngine;
use crate::ll::conn::ConnError;
use crate::ll::sched::{Expiry, LinkWindow, ScheduledLink};
use crate::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use crate::rf::LinkRadio;
use crate::time::InstantUs;

use super::central::CentralLink;
use super::{step as peripheral_step, Control, LinkHost, Session, SessionLink};

/// A slot that can be a Peripheral or a Central link.
// The two engines differ in size by design; a slot holds exactly one of them.
#[allow(clippy::large_enum_variant)]
pub enum CpLink<E: AesEngine> {
    Peripheral(SessionLink<E>),
    Central(CentralLink<E>),
}

impl<E: AesEngine> CpLink<E> {
    pub fn peripheral(session: Session<E>) -> Self {
        Self::Peripheral(SessionLink::new(session))
    }

    pub fn central(link: CentralLink<E>) -> Self {
        Self::Central(link)
    }

    pub fn as_central(&self) -> Option<&CentralLink<E>> {
        match self {
            Self::Central(link) => Some(link),
            Self::Peripheral(_) => None,
        }
    }

    pub fn as_central_mut(&mut self) -> Option<&mut CentralLink<E>> {
        match self {
            Self::Central(link) => Some(link),
            Self::Peripheral(_) => None,
        }
    }

    pub fn as_session(&self) -> Option<&Session<E>> {
        match self {
            Self::Peripheral(link) => Some(&link.session),
            Self::Central(_) => None,
        }
    }

    /// Drive the held engine once; the table owns event advancement.
    ///
    /// # Safety
    ///
    /// `rx` and `tx` must stay valid at the same address until `stop` confirms
    /// idle or the device resets. A primed peripheral backend writes an Empty
    /// PDU placeholder into `tx` and may send it; the CPU replaces that
    /// placeholder before T_IFS. The radio must not be moved, reused or
    /// dropped in the meantime, and its `stop` must be truthful.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn step<H: LinkHost<Aes = E>, R: LinkRadio, C: InstantUs>(
        &mut self,
        host: &mut H,
        radio: &mut R,
        clock: &C,
        rx: &mut DmaBuf<RX_DMA_MIN>,
        tx: &mut DmaBuf<MAX_PDU>,
        finish: u32,
    ) -> Control {
        // SAFETY: forwarded from this unsafe entry point's caller.
        match self {
            Self::Peripheral(link) => unsafe {
                peripheral_step(&mut link.session, host, radio, clock, rx, tx, finish)
            },
            Self::Central(link) => unsafe {
                super::central::step(link, host, radio, clock, rx, tx, finish)
            },
        }
    }

    /// True once if the last [`step`] ran a connection event body.
    pub fn take_event_served(&mut self) -> bool {
        match self {
            Self::Peripheral(link) => link.session.take_event_served(),
            Self::Central(link) => link.take_event_served(),
        }
    }
}

impl<E: AesEngine> ScheduledLink for CpLink<E> {
    fn window(&self) -> LinkWindow {
        let window = match self {
            Self::Peripheral(link) => link.window(),
            Self::Central(link) => link.window(),
        };
        #[cfg(all(feature = "ch592", feature = "dual-link"))]
        {
            // After scanning or serving the other role, allow for the table
            // dispatch, Host snapshot and channel/AA restore before RF arm.
            // Earlier dispatch does not move the anchor or advance the event.
            let mut window = window;
            if let Self::Peripheral(link) = self {
                let start = link.session.conn.rx_start_us();
                window.prepare_us = start.wrapping_sub(super::central::PREPARE_LEAD_US);
                window.latest_start_us = start;
                // A Linux Central can follow the first reply with more ATT
                // traffic in the same event. Keep a bounded additional slot.
                window.reservation_end_us = window.reservation_end_us.wrapping_add(1_800);
            }
            window.latest_start_us = window.latest_start_us.wrapping_sub(300);
            window
        }
        #[cfg(not(all(feature = "ch592", feature = "dual-link")))]
        window
    }

    fn advance_one(&mut self) -> Result<(), ConnError> {
        match self {
            Self::Peripheral(link) => link.advance_one(),
            Self::Central(link) => link.advance_one(),
        }
    }

    fn expiry(&self, now: u32) -> Option<Expiry> {
        match self {
            Self::Peripheral(link) => link.expiry(now),
            Self::Central(link) => link.expiry(now),
        }
    }
}
