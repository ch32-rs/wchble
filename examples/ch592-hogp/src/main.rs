//! CH592 LE Secure Connections keyboard client with a volatile session.
#![no_std]
#![no_main]

extern crate p256_min as _;
#[path = "../../ch592-common/initiator.rs"]
mod board;
#[path = "../../ch58x-common/central.rs"]
mod central;
#[path = "../../ch592-common/entropy.rs"]
mod entropy;
#[path = "../../ch592-central/src/initiate.rs"]
mod initiate;
mod keyboard;
use board::{init_board, scan, ticks, DMA, LOCAL};
