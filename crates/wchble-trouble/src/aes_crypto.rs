//! `embassy-crypto` AES-128 ECB and RFC 4493 CMAC drivers for CH582/CH583/CH592.
//!
//! Trouble's SMP needs AES-128 ECB and CMAC. The CH582/CH583/CH592 AES block lives
//! at `0x4000_C300` next to the RF registers, so these drivers are only called
//! from Host context, where the radio has been stopped. The key is reloaded on
//! every operation because the RF IP may displace it between Host polls.
//!
//! If the hardware block does not complete, encryption falls back to the
//! library's software AES so a timeout cannot silently produce a wrong tag.

use embassy_crypto::driver::{Aes128Cmac, Aes128Ecb, InOutBuf};
use wchble::crypto::Aes128;
#[cfg(target_arch = "riscv32")]
use wchble::crypto::AesEngine;
#[cfg(all(target_arch = "riscv32", feature = "aes-ch583"))]
use wchble::rf::family::ch583::Ch583Aes as HardwareAes;
#[cfg(all(target_arch = "riscv32", feature = "aes-ch592"))]
use wchble::rf::family::ch592::Ch592Aes as HardwareAes;

struct EcbDriver;

impl Aes128Ecb for EcbDriver {
    type Context = [u8; 16];

    fn init(key: &[u8; 16]) -> Self::Context {
        *key
    }

    fn encrypt_blocks(ctx: &Self::Context, blocks: InOutBuf<'_, '_, u8>) {
        let out = blocks.into_out_with_copied_in();
        if out.is_empty() {
            return;
        }
        let mut encryptor = BlockEncryptor::new(ctx);
        for chunk in out.chunks_exact_mut(16) {
            let block: &mut [u8; 16] = chunk.try_into().unwrap();
            encryptor.encrypt(block);
        }
    }

    fn decrypt_blocks(_ctx: &Self::Context, _blocks: InOutBuf<'_, '_, u8>) {
        // BLE SMP only uses raw AES encryption (CMAC and the h/f/g functions).
        panic!("AES-128 ECB decryption is not supported by the radio AES driver");
    }
}

embassy_crypto::aes128_ecb_impl!(EcbDriver);

struct CmacDriver;

impl Aes128Cmac for CmacDriver {
    type Context = CmacState;

    fn init(key: &[u8; 16]) -> Self::Context {
        CmacState::new(key)
    }

    fn update(ctx: &mut Self::Context, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let key = ctx.key;
        let mut encryptor = BlockEncryptor::new(&key);
        ctx.update(data, &mut |block| encryptor.encrypt(block));
    }

    fn finalize(ctx: Self::Context, out: &mut [u8; 16]) {
        let key = ctx.key;
        let mut encryptor = BlockEncryptor::new(&key);
        *out = ctx.finalize(&mut |block| encryptor.encrypt(block));
    }

    fn reset(ctx: &mut Self::Context) {
        ctx.reset();
    }
}

embassy_crypto::aes128_cmac_impl!(CmacDriver);

/// Loads the radio hardware engine on first use and switches to software AES
/// only if the hardware reports a timeout.
struct BlockEncryptor<'a> {
    key: &'a [u8; 16],
    #[cfg(target_arch = "riscv32")]
    hw: Option<HardwareAes>,
    #[cfg(target_arch = "riscv32")]
    use_software: bool,
}

impl<'a> BlockEncryptor<'a> {
    fn new(key: &'a [u8; 16]) -> Self {
        Self {
            key,
            #[cfg(target_arch = "riscv32")]
            hw: None,
            #[cfg(target_arch = "riscv32")]
            use_software: false,
        }
    }

    fn encrypt(&mut self, block: &mut [u8; 16]) {
        #[cfg(target_arch = "riscv32")]
        if !self.use_software {
            let engine = self.hw.get_or_insert_with(|| HardwareAes::new(self.key));
            if engine.encrypt_block(block).is_ok() {
                return;
            }
            self.use_software = true;
        }
        software_encrypt_block(self.key, block);
    }
}

#[cold]
#[inline(never)]
fn software_encrypt_block(key: &[u8; 16], block: &mut [u8; 16]) {
    Aes128::new(key).encrypt_block(block);
}

/// Streaming RFC 4493 AES-CMAC state, independent of the AES backend.
#[derive(Clone)]
pub(crate) struct CmacState {
    key: [u8; 16],
    k1: [u8; 16],
    k2: [u8; 16],
    state: [u8; 16],
    buf: [u8; 16],
    buf_len: u8,
    subkeys_ready: bool,
}

impl CmacState {
    fn new(key: &[u8; 16]) -> Self {
        Self {
            key: *key,
            k1: [0; 16],
            k2: [0; 16],
            state: [0; 16],
            buf: [0; 16],
            buf_len: 0,
            subkeys_ready: false,
        }
    }

    fn reset(&mut self) {
        self.state = [0; 16];
        self.buf = [0; 16];
        self.buf_len = 0;
    }

    fn update(&mut self, mut data: &[u8], encrypt: &mut impl FnMut(&mut [u8; 16])) {
        if data.is_empty() {
            return;
        }
        if self.buf_len == 16 {
            // More data follows, so the buffered block is not the final block.
            let block = self.buf;
            absorb_block(&mut self.state, &block, encrypt);
            self.buf_len = 0;
        }
        if self.buf_len > 0 {
            let start = usize::from(self.buf_len);
            let take = core::cmp::min(16 - start, data.len());
            self.buf[start..start + take].copy_from_slice(&data[..take]);
            self.buf_len += take as u8;
            data = &data[take..];
            if data.is_empty() {
                return;
            }
            // More data follows, so the filled buffer is not the final block.
            let block = self.buf;
            absorb_block(&mut self.state, &block, encrypt);
            self.buf_len = 0;
        }
        while data.len() > 16 {
            let block: [u8; 16] = data[..16].try_into().unwrap();
            absorb_block(&mut self.state, &block, encrypt);
            data = &data[16..];
        }
        self.buf[..data.len()].copy_from_slice(data);
        self.buf_len = data.len() as u8;
    }

    fn finalize(mut self, encrypt: &mut impl FnMut(&mut [u8; 16])) -> [u8; 16] {
        if !self.subkeys_ready {
            let mut l = [0u8; 16];
            encrypt(&mut l);
            self.k1 = dbl(&l);
            self.k2 = dbl(&self.k1);
            self.subkeys_ready = true;
        }
        let last = if self.buf_len == 16 {
            xor_block(&self.buf, &self.k1)
        } else {
            let len = usize::from(self.buf_len);
            let mut padded = [0u8; 16];
            padded[..len].copy_from_slice(&self.buf[..len]);
            padded[len] = 0x80;
            xor_block(&padded, &self.k2)
        };
        let mut tag = xor_block(&self.state, &last);
        encrypt(&mut tag);
        tag
    }
}

fn absorb_block(state: &mut [u8; 16], block: &[u8; 16], encrypt: &mut impl FnMut(&mut [u8; 16])) {
    let mut x = xor_block(state, block);
    encrypt(&mut x);
    *state = x;
}

fn xor_block(a: &[u8; 16], b: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = a[i] ^ b[i];
    }
    out
}

/// Multiply a 128-bit big-endian block by x in GF(2^128) using the
/// RFC 4493 constant `Rb = 0x87`.
fn dbl(block: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    let mut carry = 0u8;
    for i in (0..16).rev() {
        out[i] = (block[i] << 1) | carry;
        carry = block[i] >> 7;
    }
    if block[0] & 0x80 != 0 {
        out[15] ^= 0x87;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::CmacState;
    use alloc::vec::Vec;
    use wchble::crypto::Aes128;

    const KEY: [u8; 16] = [
        0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f,
        0x3c,
    ];

    fn hex(bytes: &[u8]) -> [u8; 16] {
        bytes.try_into().unwrap()
    }

    fn cmac(chunks: &[&[u8]]) -> [u8; 16] {
        let mut state = CmacState::new(&KEY);
        let cipher = Aes128::new(&KEY);
        let mut encrypt = |block: &mut [u8; 16]| cipher.encrypt_block(block);
        for chunk in chunks {
            state.update(chunk, &mut encrypt);
        }
        state.finalize(&mut encrypt)
    }

    #[test]
    fn rfc4493_example_1_empty() {
        let expected = hex(&[
            0xbb, 0x1d, 0x69, 0x29, 0xe9, 0x59, 0x37, 0x28, 0x7f, 0xa3, 0x7d, 0x12, 0x9b, 0x75,
            0x67, 0x46,
        ]);
        assert_eq!(cmac(&[]), expected);
        assert_eq!(cmac(&[&[]]), expected);
    }

    #[test]
    fn rfc4493_example_2_16_bytes() {
        let msg: &[u8] = &[
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a,
        ];
        let expected = hex(&[
            0x07, 0x0a, 0x16, 0xb4, 0x6b, 0x4d, 0x41, 0x44, 0xf7, 0x9b, 0xdd, 0x9d, 0xd0, 0x4a,
            0x28, 0x7c,
        ]);
        assert_eq!(cmac(&[msg]), expected);
        let split: Vec<&[u8]> = msg.chunks(3).collect();
        assert_eq!(cmac(&split), expected);
    }

    #[test]
    fn rfc4493_example_3_40_bytes() {
        let msg: &[u8] = &[
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a, 0xae, 0x2d, 0x8a, 0x57, 0x1e, 0x03, 0xac, 0x9c, 0x9e, 0xb7, 0x6f, 0xac,
            0x45, 0xaf, 0x8e, 0x51, 0x30, 0xc8, 0x1c, 0x46, 0xa3, 0x5c, 0xe4, 0x11,
        ];
        let expected = hex(&[
            0xdf, 0xa6, 0x67, 0x47, 0xde, 0x9a, 0xe6, 0x30, 0x30, 0xca, 0x32, 0x61, 0x14, 0x97,
            0xc8, 0x27,
        ]);
        assert_eq!(cmac(&[msg]), expected);
        let split: Vec<&[u8]> = msg.chunks(7).collect();
        assert_eq!(cmac(&split), expected);
    }

    #[test]
    fn rfc4493_example_4_64_bytes() {
        let msg: &[u8] = &[
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a, 0xae, 0x2d, 0x8a, 0x57, 0x1e, 0x03, 0xac, 0x9c, 0x9e, 0xb7, 0x6f, 0xac,
            0x45, 0xaf, 0x8e, 0x51, 0x30, 0xc8, 0x1c, 0x46, 0xa3, 0x5c, 0xe4, 0x11, 0xe5, 0xfb,
            0xc1, 0x19, 0x1a, 0x0a, 0x52, 0xef, 0xf6, 0x9f, 0x24, 0x45, 0xdf, 0x4f, 0x9b, 0x17,
            0xad, 0x2b, 0x41, 0x7b, 0xe6, 0x6c, 0x37, 0x10,
        ];
        let expected = hex(&[
            0x51, 0xf0, 0xbe, 0xbf, 0x7e, 0x3b, 0x9d, 0x92, 0xfc, 0x49, 0x74, 0x17, 0x79, 0x36,
            0x3c, 0xfe,
        ]);
        assert_eq!(cmac(&[msg]), expected);
        let split: Vec<&[u8]> = msg.chunks(5).collect();
        assert_eq!(cmac(&split), expected);
    }

    #[test]
    fn reset_keeps_key_and_clears_message() {
        let msg: &[u8] = b"first message";
        let expected = cmac(&[msg]);
        let mut state = CmacState::new(&KEY);
        let cipher = Aes128::new(&KEY);
        let mut encrypt = |block: &mut [u8; 16]| cipher.encrypt_block(block);
        state.update(msg, &mut encrypt);
        state.reset();
        state.update(msg, &mut encrypt);
        assert_eq!(state.finalize(&mut encrypt), expected);
    }

    #[test]
    fn embassy_crypto_cmac_driver_matches_rfc4493_and_resets() {
        let msg: &[u8] = &[
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a, 0xae, 0x2d, 0x8a, 0x57, 0x1e, 0x03, 0xac, 0x9c, 0x9e, 0xb7, 0x6f, 0xac,
            0x45, 0xaf, 0x8e, 0x51, 0x30, 0xc8, 0x1c, 0x46, 0xa3, 0x5c, 0xe4, 0x11,
        ];
        let expected = hex(&[
            0xdf, 0xa6, 0x67, 0x47, 0xde, 0x9a, 0xe6, 0x30, 0x30, 0xca, 0x32, 0x61, 0x14, 0x97,
            0xc8, 0x27,
        ]);

        let mut mac = embassy_crypto::Aes128Cmac::new(&KEY);
        mac.update(&msg[..16]);
        mac.update(&msg[16..]);
        assert_eq!(mac.finalize(), expected);

        // Trouble's f5 uses finalize_key(): clone + finalize, then reset and
        // reuse the same keyed MAC state.
        let mut mac = embassy_crypto::Aes128Cmac::new(&KEY);
        mac.update(msg);
        assert_eq!(mac.clone().finalize(), expected);
        mac.reset();
        mac.update(msg);
        assert_eq!(mac.finalize(), expected);
    }

    #[test]
    fn embassy_crypto_ecb_driver_encrypts_blocks() {
        let fips_key = [
            0x00u8, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let plaintext = [
            0x00u8, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let expected = [
            0x69u8, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ];
        let cipher = embassy_crypto::Aes128::new(&fips_key);

        let mut in_place = plaintext;
        cipher.encrypt_block(&mut in_place);
        assert_eq!(in_place, expected);

        let mut output = [0u8; 16];
        cipher
            .encrypt_blocks_to(&plaintext, &mut output)
            .expect("one complete block");
        assert_eq!(output, expected);
    }
}
