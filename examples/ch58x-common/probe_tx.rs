//! Blocking TX for standalone probes that use panic-halt.
#[cfg(test)]
use crate as wchble;
use wchble::{rf::LinkRadio, time::InstantUs, Error, Result};

pub trait ProbeTx: LinkRadio {
    fn tx_or_park<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        start: Option<u32>,
    ) -> Result<()> {
        // SAFETY: On either potentially live DMA error, keep the frame and
        // radio borrowed until idle. These binaries halt without unwinding
        // on assertion failure, including in release builds.
        let result = unsafe { self.tx_basic(clock, frame, 0, start) };
        if matches!(result, Err(Error::Busy | Error::Timeout)) {
            assert!(self.stop(clock), "TX stop unconfirmed");
        }
        result
    }
}

impl<R: LinkRadio> ProbeTx for R {}
