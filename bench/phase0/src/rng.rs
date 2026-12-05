//! Deterministic RNG for the bootstrap intervals (`matrix.json`, `gate.json`).
//!
//! §15.1.10 rule 5 requires the same input to give the same artifact; a
//! `sha256`-seeded xorshift64* needs no dependency and cannot drift between runs
//! or machines.

use sha2::{Digest, Sha256};

pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: &str) -> Self {
        let digest = Sha256::digest(seed.as_bytes());
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&digest[..8]);
        Self(u64::from_be_bytes(bytes) | 1)
    }

    pub(crate) fn below(&mut self, bound: usize) -> usize {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) % bound as u64) as usize
    }
}
