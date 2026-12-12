//! Link-layer state machines (legacy adv, connection, ACL, LL control).

pub mod acl;
pub mod adv;
pub mod central;
pub mod conn;
pub mod ctrl;
pub mod dle;
pub mod dtm;
pub mod enc;
pub mod link;
#[cfg(feature = "controller")]
pub mod privacy;
pub mod scan;
pub mod sched;
pub mod sync;

/// High-level LL role for the scaffold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Role {
    Advertiser,
    Scanner,
    Peripheral,
    Central,
}

/// Link-layer engine shell used by the soft HCI controller.
#[derive(Debug, Default)]
pub struct LinkLayer {
    pub role: Option<Role>,
    pub adv: adv::AdvState,
    /// Extended advertising set 0 (X2a: non-connectable, non-scannable).
    pub ext_adv: adv::ExtAdvState,
    /// Periodic advertising set 0, attached to `ext_adv`.
    pub periodic: adv::PeriodicAdvState,
    pub conn: conn::ConnState,
}

impl LinkLayer {
    pub fn new() -> Self {
        Self::default()
    }
}
