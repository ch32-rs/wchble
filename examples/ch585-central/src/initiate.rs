//! Legacy ADV_IND selection for the standalone CH585 initiator.
#[cfg(test)]
use crate as wchble;
use wchble::hci::{runner::CreateConnRequest, SoftRunner};
use wchble::ll::{conn::ConnectParams, privacy::MAX_FILTER_ACCEPT_LIST};

pub struct Targets([Option<(u8, [u8; 6])>; MAX_FILTER_ACCEPT_LIST]);

impl Targets {
    // The controller disallows list edits during filtered initiation. Snapshot
    // all slots (including holes) before RX to keep the TX arm path RAM-only.
    pub fn new(soft: &SoftRunner, request: &CreateConnRequest) -> Self {
        let mut targets = [None; MAX_FILTER_ACCEPT_LIST];
        if request.use_accept_list {
            for (i, slot) in targets.iter_mut().enumerate() {
                *slot = soft
                    .filter_accept_entry(i)
                    .filter(|&(kind, addr)| !soft.blocks_identity(kind, addr));
            }
        } else {
            targets[0] = Some((u8::from(request.peer_random), request.peer_addr));
        }
        Self(targets)
    }

    // Patch the prebuilt CONNECT_IND and the session from the same advertiser.
    // A previous TX arm may have failed, so replace both RxAdd and ChSel.
    #[inline(always)]
    pub fn select(&self, adv: &[u8], ind: &mut [u8], params: &mut ConnectParams) -> bool {
        if !(8..=39).contains(&adv.len()) || adv[0] & 0x0f != 0 {
            return false;
        }
        let random = adv[0] & 0x40 != 0;
        let addr = [adv[2], adv[3], adv[4], adv[5], adv[6], adv[7]];
        if !self
            .0
            .iter()
            .flatten()
            .any(|&(kind, a)| kind == u8::from(random) && a == addr)
        {
            return false;
        }
        params.peer_addr = addr;
        params.peer_random = random;
        params.chsel = adv[0] & 0x20 != 0;
        ind[0] = (ind[0] & !0xa0) | (adv[0] & 0x20) | ((adv[0] & 0x40) << 1);
        ind[8..14].copy_from_slice(&addr);
        true
    }
}
