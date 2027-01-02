//! Host-side selection after the controller has checked TargetA.
#[cfg(test)]
use crate as wchble;
use bt_hci::param::LeAdvEventKind;
use wchble::storage::bond::PersistedBond;

/// Directed reports carry no AD data. Match an identity from the boot bonds
/// by address and type, normalizing HCI identity types for the accept list.
/// Unresolved RPAs still go through the Host's IRK lookup.
pub fn directed_identity(
    event: LeAdvEventKind,
    kind: u8,
    address: [u8; 6],
    bonds: &[PersistedBond],
) -> Option<(u8, [u8; 6])> {
    if event != LeAdvEventKind::AdvDirectInd || kind > 3 {
        return None;
    }
    let mut stored = address;
    stored.reverse();
    bonds.iter().find_map(|bond| {
        (bond.is_bonded && bond.address_kind & 1 == kind & 1 && bond.address == stored)
            .then_some((kind & 1, address))
    })
}
