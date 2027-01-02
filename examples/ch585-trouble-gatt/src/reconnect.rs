//! Host-side selection after the controller has checked TargetA.
#[cfg(test)]
use crate as wchble;
use wchble::ll::privacy::{is_resolvable, rpa_from};
use wchble::storage::bond::PersistedBond;

/// Directed reports carry no AD data. Match an identity from the boot bonds
/// by address and type, normalizing HCI identity types for the accept list.
/// A peer may also send an RPA before the controller has loaded its IRK.
pub fn directed_identity(
    kind: u8,
    address: [u8; 6],
    bonds: &[PersistedBond],
) -> Option<(u8, [u8; 6])> {
    if kind > 3 {
        return None;
    }
    bonds.iter().filter(|bond| bond.is_bonded).find_map(|bond| {
        let mut identity = bond.address;
        identity.reverse();
        let identity_kind = bond.address_kind & 1;
        let matched = if kind == 1 && is_resolvable(address) {
            let irk = bond.irk?;
            irk != [0; 16] && rpa_from(&irk, [address[3], address[4], address[5]]) == address
        } else {
            identity_kind == kind & 1 && identity == address
        };
        matched.then_some((identity_kind, identity))
    })
}
