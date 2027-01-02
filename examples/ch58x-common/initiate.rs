//! Legacy connectable advertisement selection for the standalone and dual-role CH585 initiators.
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
    // A resolved local TargetA is valid only with this exact TxAdd and AdvA.
    directed: Option<(bool, [u8; 6], [u8; 6])>,
}

impl Target {
    #[inline(always)]
    fn matches(&self, random: bool, addr: [u8; 6]) -> bool {
        (self.allow_raw && self.kind == u8::from(random) && self.address == addr)
            || (random && self.rpa == Some(addr))
    }
}

pub struct Targets {
    entries: [Option<Target>; MAX_FILTER_ACCEPT_LIST],
    use_accept_list: bool,
    own: ([u8; 6], bool),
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
                directed: None,
            })
        });
        let mut targets = Self {
            entries,
            use_accept_list: request.use_accept_list,
            own: soft.initiator_addr(request),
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
        if !(8..=39).contains(&adv.len()) || usize::from(adv[1]) + 2 != adv.len() {
            return None;
        }
        match adv[0] & 0x0f {
            0 => {}
            1 if adv.len() == 14 => {}
            _ => return None,
        }
        Some((adv[0] & 0x40 != 0, adv[2..8].try_into().ok()?))
    }

    // Resolve only after RX has stopped. A later advertisement can then be
    // answered in T_IFS with a RAM lookup, even with interleaved advertisers.
    pub fn observe(
        &mut self,
        soft: &mut SoftRunner,
        adv: &[u8],
        fallback: impl FnOnce([u8; 6]) -> Option<(u8, [u8; 6])>,
    ) {
        let Some((random, addr)) = Self::advertiser(adv) else {
            return;
        };
        let directed = if adv[0] & 0x0f == 1 {
            let rx_add = adv[0] & 0x80 != 0;
            let target = adv[8..14].try_into().unwrap();
            if (target, rx_add) == self.own {
                None
            } else if rx_add
                && is_resolvable(target)
                && soft.directed_target_matches(
                    u8::from(self.own.1),
                    true,
                    random,
                    Some(addr),
                    target,
                )
            {
                Some((random, addr, target))
            } else {
                // A frame for someone else must not replace our cached AdvA.
                return;
            }
        } else {
            None
        };
        if let Some(peer) = self
            .entries
            .iter_mut()
            .flatten()
            .find(|t| t.matches(random, addr))
        {
            if directed.is_some() {
                peer.directed = directed;
            }
            return;
        }
        if !random || !is_resolvable(addr) {
            return;
        }
        // Only the dual-role accept list may fall back to stored bonds.
        let resolved = soft.resolve_peer(addr, true).or_else(|| {
            if self.use_accept_list {
                fallback(addr)
            } else {
                None
            }
        });
        if let Some((kind, identity)) = resolved {
            for peer in self.entries.iter_mut().flatten() {
                if peer.kind == kind && peer.address == identity {
                    peer.rpa = Some(addr);
                    peer.directed = directed;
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
    fn matching_peer(&self, random: bool, addr: [u8; 6]) -> Option<&Target> {
        for slot in &self.entries {
            let Some(peer) = slot else { continue };
            if peer.matches(random, addr) {
                return Some(peer);
            }
        }
        None
    }

    // Patch the prebuilt CONNECT_IND and the session from the same advertiser.
    // A previous TX arm may have failed, so replace both RxAdd and ChSel.
    #[inline(always)]
    pub fn select(&self, adv: &[u8], ind: &mut [u8], params: &mut ConnectParams) -> bool {
        let Some((random, addr)) = Self::advertiser(adv) else {
            return false;
        };
        let Some(peer) = self.matching_peer(random, addr) else {
            return false;
        };
        if adv[0] & 0x0f == 1 {
            let rx_add = adv[0] & 0x80 != 0;
            let target = adv[8..14].try_into().unwrap();
            if (target, rx_add) != self.own
                && !(rx_add && peer.directed == Some((random, addr, target)))
            {
                return false;
            }
        }
        params.peer_addr = addr;
        params.peer_random = random;
        params.chsel = adv[0] & 0x20 != 0;
        ind[0] = (ind[0] & !0xa0) | (adv[0] & 0x20) | ((adv[0] & 0x40) << 1);
        ind[8..14].copy_from_slice(&addr);
        true
    }
}
