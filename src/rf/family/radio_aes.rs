//! AES-128 engine shared by the CH582/CH583 and CH592 radio blocks.
use crate::crypto::{AesEngine, AesEngineError};
use crate::rf::regs;

const CFG: usize = 0x00;
const DATA: usize = 0x18;
const KEY: usize = 0x28;
const RESET: u32 = 0x100;
const MODE_ENCRYPT: u32 = 0;
const START: u32 = 0x1;
const TIMEOUT_SPINS: u32 = 200_000;

#[derive(Debug)]
pub struct RadioAes<const AES_BASE: usize> {
    key: [u8; 16],
}

impl<const AES_BASE: usize> RadioAes<AES_BASE> {
    /// Load a session key after radio initialization.
    pub fn new(key: &[u8; 16]) -> Self {
        let mut engine = Self { key: *key };
        engine.load();
        engine
    }

    /// Rewrite the key/mode registers after RF use has displaced them.
    #[cfg_attr(
        all(target_arch = "riscv32", not(feature = "small-ram")),
        link_section = ".highcode"
    )]
    fn load(&mut self) {
        unsafe {
            regs::write(AES_BASE, CFG, RESET);
            regs::write(AES_BASE, CFG, MODE_ENCRYPT);
            for i in 0..4 {
                regs::write(AES_BASE, KEY + 4 * i, le_word(&self.key[4 * i..]));
            }
        }
    }
}

fn le_word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[cfg(feature = "controller")]
impl<const AES_BASE: usize> crate::hci::link::AesFromKey for RadioAes<AES_BASE> {
    fn from_key(key: &[u8; 16]) -> Self {
        Self::new(key)
    }
}

impl<const AES_BASE: usize> AesEngine for RadioAes<AES_BASE> {
    fn reload(&mut self) {
        self.load();
    }

    #[cfg_attr(
        all(target_arch = "riscv32", not(feature = "small-ram")),
        link_section = ".highcode"
    )]
    fn encrypt_block(&mut self, block: &mut [u8; 16]) -> Result<(), AesEngineError> {
        unsafe {
            for i in 0..4 {
                regs::write(AES_BASE, DATA + 4 * i, le_word(&block[4 * i..]));
            }
            regs::write(AES_BASE, CFG, regs::read(AES_BASE, CFG) | START);
            let mut spins = 0u32;
            while regs::read(AES_BASE, CFG) & START != 0 {
                spins += 1;
                if spins > TIMEOUT_SPINS {
                    return Err(AesEngineError::Timeout);
                }
                core::hint::spin_loop();
            }
            for i in 0..4 {
                let word = regs::read(AES_BASE, DATA + 4 * i);
                block[4 * i..4 * i + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
        Ok(())
    }
}
