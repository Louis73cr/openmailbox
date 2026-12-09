//! Cheap stand-in for `fuzz/` (cargo-fuzz needs nightly): random and mutated bytes into every
//! parser of untrusted input, which must return errors, never panic. Deterministic seed.

use mail_crypto::chain::{Block, Chain, DeviceBundle, Update};
use mail_crypto::sync::{self, Device};

/// xorshift64*: no dependency, same sequence every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn mutate(&mut self, seed: &[u8]) -> Vec<u8> {
        let mut out = seed.to_vec();
        for _ in 0..=self.below(4) {
            match self.below(5) {
                0 if !out.is_empty() => {
                    let i = self.below(out.len());
                    out[i] ^= 1 << self.below(8);
                }
                1 => out.truncate(self.below(out.len() + 1)),
                2 => {
                    let i = self.below(out.len() + 1);
                    out.insert(i, self.next() as u8);
                }
                // Overwrite 4 bytes with a length-like value: hits the u32 prefixes.
                3 if out.len() >= 4 => {
                    let i = self.below(out.len() - 3);
                    let len = [0u32, 1, 31, 32, 0xffff_ffff, self.next() as u32][self.below(6)];
                    out[i..i + 4].copy_from_slice(&len.to_be_bytes());
                }
                _ => {
                    let len = self.below(64);
                    out.extend((0..len).map(|_| self.next() as u8));
                }
            }
        }
        out
    }
}

fn check_bytes(data: &[u8]) {
    if let Ok(block) = Block::from_bytes(data) {
        assert_eq!(block.to_bytes(), data, "non-canonical block accepted");
    }
    let _ = DeviceBundle::from_bytes(data);
    if let Ok(blocks) = sync::decode_blocks(data) {
        assert_eq!(sync::encode_blocks(&blocks), data);
    }
    let _ = sync::frames(data);
    let _ = Device::load(&[7; 32], data, data);
    let text = String::from_utf8_lossy(data);
    let _ = sync::parse_qr(&text);
    let _ = sync::parse_id(&text);
}

#[test]
fn parsers_survive_random_and_mutated_input() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    // Real inputs to mutate: a chain (genesis + data), its frames, a bundle, a QR, a saved state.
    let mut device = Device::new().unwrap();
    let (_, genesis) = device.create().unwrap();
    device.accept(vec![genesis.clone()], 1).unwrap();
    let data = device.write(&[Update { object: "o", field: "f", value: Some(b"v") }]).unwrap();
    device.accept(vec![data.clone()], 2).unwrap();
    let chain = vec![genesis.clone(), data.clone()];
    let anchor = *device.chain().unwrap().anchor();
    let (state, cache) = device.save(&[7; 32]).unwrap();
    let qr = sync::qr_text(&sync::new_rendezvous().unwrap(), &device.fingerprint());
    let seeds = [genesis.to_bytes(), data.to_bytes(), sync::encode_blocks(&chain), device.bundle(), qr.into_bytes(), state.clone(), cache];

    for _ in 0..3000 {
        let seed = &seeds[rng.below(seeds.len())];
        let input = rng.mutate(seed);
        check_bytes(&input);
        // A mutated block inside an otherwise valid chain: the replay must refuse, not panic.
        if let Ok(block) = Block::from_bytes(&input) {
            let mut blocks = chain.clone();
            let at = rng.below(2);
            blocks[at] = block;
            let _ = Chain::replay(&anchor, &blocks, None, None);
            // Same, as this device reloading its cache (its own keys: decryption paths too).
            let _ = Device::load(&[7; 32], &state, &sync::encode_blocks(&blocks));
        }
    }
    for _ in 0..2000 {
        let len = rng.below(512);
        let input: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        check_bytes(&input);
    }
}
