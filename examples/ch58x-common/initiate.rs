//! Legacy ADV_IND selection for the standalone and dual-role CH585 initiators.
#[cfg(test)]
use crate as wchble;
use wchble::hci::{runner::CreateConnRequest, SoftRunner};
use wchble::ll::{
    conn::ConnectParams,
    privacy::{is_resolvable, MAX_FILTER_ACCEPT_LIST},
};

struct Target {
    kind: u8,
    address: [u8; 6],
    allow_raw: bool,
    rpa: Option<[u8; 6]>,
}

pub struct Targets {
    entries: [Option<Target>; MAX_FILTER_ACCEPT_LIST],
    use_accept_list: bool,
}

impl Targets {
    // The accept list is frozen during filtered initiation. Keep network-mode
    // identities for resolution even when their raw address is forbidden.
    pub fn new(soft: &SoftRunner, request: &CreateConnRequest) -> Self {
        let entries = core::array::from_fn(|i| {
            let (kind, address) = if request.use_accept_list {
                soft.filter_accept_entry(i)?
            } else if i == 0 {
                (u8::from(request.peer_random), request.peer_addr)
            } else {
                return None;
            };
            Some(Target {
                kind,
                address,
                allow_raw: false,
                rpa: None,
            })
        });
        let mut targets = Self {
            entries,
            use_accept_list: request.use_accept_list,
        };
        targets.refresh_privacy(soft);
        targets
    }

    // The Host can switch privacy mode between RX windows. Check it before
    // listening so the turnaround never reads the resolving list.
    pub fn refresh_privacy(&mut self, soft: &SoftRunner) {
        for target in self.entries.iter_mut().flatten() {
            target.allow_raw = !soft.blocks_identity(target.kind, target.address);
        }
    }

    #[inline(always)]
    fn advertiser(adv: &[u8]) -> Option<(bool, [u8; 6])> {
        if !(8..=39).contains(&adv.len()) || adv[0] & 0x0f != 0 {
            return None;
        }
        Some((adv[0] & 0x40 != 0, adv[2..8].try_into().ok()?))
    }

    // Resolve only after RX has stopped. A later ADV_IND can then be
    // answered in T_IFS with a RAM lookup, even with interleaved advertisers.
    pub fn observe(
        &mut self,
        soft: &mut SoftRunner,
        adv: &[u8],
        fallback: impl FnOnce([u8; 6]) -> Option<(u8, [u8; 6])>,
    ) {
        let Some((true, addr)) = Self::advertiser(adv) else {
            return;
        };
        if !is_resolvable(addr) || self.matches(true, addr) {
            return;
        }
        // Only the dual-role accept list may fall back to stored bonds.
        // Direct requests use the controller's active resolving list.
        let resolved = soft.resolve_peer(addr, true).or_else(|| {
            if self.use_accept_list {
                fallback(addr)
            } else {
                None
            }
        });
        if let Some((kind, identity)) = resolved {
            for target in self.entries.iter_mut().flatten() {
                if target.kind == kind && target.address == identity {
                    target.rpa = Some(addr);
                }
            }
        }
    }

    // After TX, retain only the identity associated with the selected AdvA.
    pub fn resolved_identity(&self, params: &ConnectParams) -> Option<(u8, [u8; 6])> {
        self.entries.iter().flatten().find_map(|target| {
            (params.peer_random && target.rpa == Some(params.peer_addr))
                .then_some((target.kind, target.address))
        })
    }

    // Iterator adapters can emit calls into Flash on this target. Keep
    // the whole comparison in the RAM-resident RX-to-TX path.
    #[inline(always)]
    fn matches(&self, random: bool, addr: [u8; 6]) -> bool {
        for slot in &self.entries {
            let Some(target) = slot else { continue };
            if (target.allow_raw && target.kind == u8::from(random) && target.address == addr)
                || (random && target.rpa == Some(addr))
            {
                return true;
            }
        }
        false
    }

    // Patch the prebuilt CONNECT_IND and the session from the same advertiser.
    // A previous TX arm may have failed, so replace both RxAdd and ChSel.
    #[inline(always)]
    pub fn select(&self, adv: &[u8], ind: &mut [u8], params: &mut ConnectParams) -> bool {
        let Some((random, addr)) = Self::advertiser(adv) else {
            return false;
        };
        if !self.matches(random, addr) {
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
