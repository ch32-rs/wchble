//! CH592 Trouble GATT client and optional concurrent server.
#![no_std]
#![no_main]

#[cfg(feature = "cp")]
mod advertise;
#[cfg(feature = "termination-audit")]
mod audit;
#[path = "../../ch592-common/initiator.rs"]
mod board;
#[path = "../../ch58x-common/central.rs"]
mod central;
mod initiate;
use board::{init_board, scan, ticks, DMA, LOCAL};
