//! Soft HCI facade for Trouble (`bt-hci` Controller traits).
//!
//! - [`SoftController`] = `ExternalController<HciTransport, N>` for the Host.
//! - [`SoftRunner`] pumps commands, ACL and connection lifecycle without blocking.
//!
//! Connected RF applications poll [`SoftRunner::pump_once`] at radio idle
//! boundaries. Advertising-only async applications can use [`SoftRunner::run`].

pub mod central;
pub mod connection;
pub mod controller;
pub mod link;
pub mod peripheral;
pub mod queue;
pub mod runner;
#[cfg(test)]
pub(crate) mod test_lock;
pub mod transport;

pub use central::{central, CentralConfig, CentralOutcome, CentralResources, CentralRunner};
pub use connection::{BridgeError, ConnectionBridge, ConnectionInfo, RadioRequest, TxAcl, TxTag};
pub use controller::{new, SoftController};
pub use link::{AesFromKey, LinkExtras, NoopExtras, RunnerHost};
pub use peripheral::{
    peripheral, pump_and_poll, BleResources, FutureIdle, IdleHook, PeripheralConfig,
    PeripheralEvent, PeripheralOutcome, PeripheralRunner, PeripheralState,
};
pub use queue::{CmdReply, HostPacket, PacketQueue};
pub use runner::SoftRunner;
pub use transport::{Error as TransportError, HciTransport};
