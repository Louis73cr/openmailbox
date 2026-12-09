//! Client side of the sync chain: one device's persisted state and the steps the apps run
//! (create, restore from the 24 words, enroll by QR, revoke, read and write records).
//! No networking: the caller moves blocks to and from the server, which only stores them.

use crate::chain::{Block, Chain, DeviceBundle, DeviceId, Update};
use crate::{
    DeviceKeys, Error, Key32, Result, derive_key, open, random_key, seal, seed_to_words,
    words_to_seed,
};
use zeroize::Zeroizing;

const STATE_AAD: &[u8] = b"omb/v1/sync/device-state";
/// seed | has_anchor | anchor | len | head | verified_at
const STATE_LEN: usize = 32 + 1 + 32 + 8 + 32 + 8;
const QR_PREFIX: &str = "omb-sync:1:";

/// This device in the sync chain. Persist [`Device::save`] after every successful step.
pub struct Device {
    keys: DeviceKeys,
    /// Recovery device id of the chain: derived from the 24 words, or pinned on first membership.
    anchor: Option<DeviceId>,
    blocks: Vec<Block>,
    /// Unix seconds of the last pull that verified the whole chain; 0 = never.
    verified_at: u64,
    chain: Option<Chain>,
}

impl Device {
    /// A new device with fresh keys, member of no chain yet.
    pub fn new() -> Result<Self> {
        Ok(Self {
            keys: DeviceKeys::generate()?,
            anchor: None,
            blocks: Vec::new(),
            verified_at: 0,
            chain: None,
        })
    }

    /// `key`: 32-byte local vault key. `sealed`: the state, `blocks`: the cached chain, both from
    /// [`Device::save`]. The cache is re-verified against the sealed (len, head): a rolled back or
    /// edited cache is refused.
    pub fn load(key: &[u8; 32], sealed: &[u8], blocks: &[u8]) -> Result<Self> {
        let state = open(&state_key(key), sealed, STATE_AAD)?;
        if state.len() != STATE_LEN {
            return Err(Error::Invalid("sync state"));
        }
        let (seed, rest) = state.split_at(32);
        let anchor = (rest[0] == 1).then(|| rest[1..33].try_into().unwrap());
        let len = u64::from_be_bytes(rest[33..41].try_into().unwrap());
        let head: [u8; 32] = rest[41..73].try_into().unwrap();
        let verified_at = u64::from_be_bytes(rest[73..81].try_into().unwrap());
        let mut device = Self {
            keys: DeviceKeys::from_seed(seed.try_into().unwrap()),
            anchor,
            blocks: decode_blocks(blocks)?,
            verified_at,
            chain: None,
        };
        if let Some(anchor) = &device.anchor {
            let me = Some(&device.keys);
            device.chain = Some(Chain::replay(anchor, &device.blocks, Some((len, head)), me)?);
        }
        Ok(device)
    }

    /// (sealed state, block cache) to write to disk.
    pub fn save(&self, key: &[u8; 32]) -> Result<(Vec<u8>, Vec<u8>)> {
        let mut state = Zeroizing::new(Vec::with_capacity(STATE_LEN));
        state.extend_from_slice(self.keys.seed());
        state.push(self.anchor.is_some() as u8);
        state.extend_from_slice(&self.anchor.unwrap_or_default());
        let (len, head) = self.chain.as_ref().map_or((0, [0; 32]), |c| (c.len(), c.head()));
        state.extend_from_slice(&len.to_be_bytes());
        state.extend_from_slice(&head);
        state.extend_from_slice(&self.verified_at.to_be_bytes());
        Ok((seal(&state_key(key), &state, STATE_AAD)?, encode_blocks(&self.blocks)))
    }

    pub fn fingerprint(&self) -> DeviceId {
        DeviceBundle::of(&self.keys).fingerprint()
    }

    /// Public keys, posted to the rendezvous for QR enrollment.
    pub fn bundle(&self) -> Vec<u8> {
        DeviceBundle::of(&self.keys).to_bytes()
    }

    /// The verified chain, once this device has pulled one it is pinned to.
    pub fn chain(&self) -> Option<&Chain> {
        self.chain.as_ref()
    }

    pub fn is_member(&self) -> bool {
        self.chain.as_ref().is_some_and(|c| c.is_member(&self.fingerprint()))
    }

    pub fn verified_at(&self) -> u64 {
        self.verified_at
    }

    /// Number of blocks held: pull the server's blocks from this seq.
    pub fn len(&self) -> u64 {
        self.blocks.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// New chain (recovery device + this one). Returns the 24 words to show once (never stored
    /// here: a revoked device that kept them could re-add itself) and the genesis block to post,
    /// then [`Device::accept`].
    pub fn create(&self) -> Result<(Zeroizing<String>, Block)> {
        if self.anchor.is_some() {
            return Err(Error::Invalid("already in a chain"));
        }
        let seed = random_key()?;
        let genesis = Chain::genesis(&DeviceKeys::recovery(&seed), &DeviceBundle::of(&self.keys))?;
        Ok((seed_to_words(&seed), genesis))
    }

    /// Joins the chain of these 24 words: pins it, verifies `server_blocks` (the whole chain)
    /// and returns the block, signed by the recovery device, that adds this device. Post it, then
    /// [`Device::accept`] with `server_blocks` followed by it.
    pub fn restore(&mut self, words: &str, server_blocks: &[Block]) -> Result<Block> {
        let recovery = DeviceKeys::recovery(&*words_to_seed(words)?);
        let anchor = DeviceBundle::of(&recovery).fingerprint();
        let chain = Chain::replay(&anchor, server_blocks, None, Some(&recovery))?;
        let block = chain.add_member(&recovery, &DeviceBundle::of(&self.keys))?;
        // The phrase is the root of trust: it replaces whatever this device was pinned to.
        self.anchor = Some(anchor);
        self.blocks.clear();
        self.chain = None;
        Ok(block)
    }

    /// Appends blocks fetched from (or accepted by) the server and verifies the whole chain.
    /// Without an anchor yet (device enrolled by QR), the genesis author is pinned only once the
    /// chain lists this device: compare [`chain_code`] on both screens to rule out a fake chain.
    /// On error nothing changes.
    pub fn accept(&mut self, new: Vec<Block>, now: u64) -> Result<()> {
        let mut all = self.blocks.clone();
        all.extend(new);
        let pinned = self.anchor;
        let Some(anchor) = pinned.or_else(|| all.first().map(|b| b.author)) else {
            return Ok(());
        };
        let known = self.chain.as_ref().map(|c| (c.len(), c.head()));
        let chain = Chain::replay(&anchor, &all, known, Some(&self.keys))?;
        if pinned.is_none() && !chain.is_member(&self.fingerprint()) {
            return Ok(());
        }
        self.anchor = Some(anchor);
        self.blocks = all;
        self.chain = Some(chain);
        self.verified_at = now;
        Ok(())
    }

    fn member_chain(&self) -> Result<&Chain> {
        self.chain
            .as_ref()
            .filter(|c| c.is_member(&self.fingerprint()))
            .ok_or(Error::Invalid("this device is not a member of the chain"))
    }

    /// Block adding the device shown in a scanned QR, its keys fetched from the rendezvous.
    pub fn add_device(&self, fingerprint: &DeviceId, fetched_bundle: &[u8]) -> Result<Block> {
        let bundle = DeviceBundle::verify_fetched(fetched_bundle, fingerprint)?;
        self.member_chain()?.add_member(&self.keys, &bundle)
    }

    /// Blocks removing a device, to post together: the removal (new epoch key, wrapped to the
    /// remaining members only), then the current state re-written under that key, so readers of
    /// the state never need an epoch key the removed device held.
    pub fn revoke(&self, id: &DeviceId) -> Result<Vec<Block>> {
        let chain = self.member_chain()?;
        let removal = chain.remove_member(&self.keys, id)?;
        if chain.records().next().is_none() {
            return Ok(vec![removal]);
        }
        let mut blocks = self.blocks.clone();
        blocks.push(removal.clone());
        let after = Chain::replay(chain.anchor(), &blocks, None, Some(&self.keys))?;
        Ok(vec![removal, after.snapshot(&self.keys)?])
    }

    /// Data block with these field updates (per-field last writer wins, in chain order).
    pub fn write(&self, updates: &[Update]) -> Result<Block> {
        self.member_chain()?.write(&self.keys, updates)
    }
}

fn state_key(vault_key: &[u8; 32]) -> Key32 {
    derive_key(vault_key, "sync/device-state")
}

/// Code of a chain, shown on both devices when enrolling by QR: equal codes = same chain.
/// 10 BIP39 English words = the first 110 bits of the anchor, so a server forging a chain with
/// the same code needs ~2^110 work.
pub fn chain_code(anchor: &DeviceId) -> String {
    let words = bip39::Language::English.word_list();
    let bits = u128::from_be_bytes(anchor[..16].try_into().unwrap());
    (1..=10)
        .map(|i| words[(bits >> (128 - 11 * i)) as usize & 0x7ff])
        .collect::<Vec<_>>()
        .join(" ")
}

/// QR text shown by a new device: rendezvous id (random) and fingerprint of its public keys.
pub fn qr_text(rendezvous: &str, fingerprint: &DeviceId) -> String {
    format!("{QR_PREFIX}{rendezvous}:{}", hex(fingerprint))
}

/// Inverse of [`qr_text`].
pub fn parse_qr(text: &str) -> Result<(String, DeviceId)> {
    let bad = Error::Invalid("not an Open Mailbox device QR code");
    let Some((rendezvous, fp)) = text.trim().strip_prefix(QR_PREFIX).and_then(|r| r.split_once(':')) else {
        return Err(bad);
    };
    if !valid_rendezvous(rendezvous) {
        return Err(bad);
    }
    Ok((rendezvous.to_owned(), parse_id(fp)?))
}

/// Fresh random rendezvous id (32 hex chars).
pub fn new_rendezvous() -> Result<String> {
    Ok(hex(&random_key()?[..16]))
}

/// What the server accepts as a rendezvous id.
pub fn valid_rendezvous(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 64 hex chars -> device id.
pub fn parse_id(text: &str) -> Result<DeviceId> {
    let bad = || Error::Invalid("device id must be 64 hex characters");
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad());
    }
    let mut id = [0u8; 32];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(id)
}

// ---------------------------------------------------------------- Framing (wire and disk)

/// Appends u32 big-endian length || bytes.
pub fn put_frame(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&u32::try_from(bytes.len()).expect("frame under 4 GiB").to_be_bytes());
    out.extend_from_slice(bytes);
}

/// Splits concatenated frames; any truncation is an error.
pub fn frames(mut bytes: &[u8]) -> Result<Vec<&[u8]>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let bad = Error::Invalid("truncated frame");
        let (len, rest) = bytes.split_at_checked(4).ok_or(bad)?;
        let len = u32::from_be_bytes(len.try_into().unwrap()) as usize;
        let (frame, rest) = rest.split_at_checked(len).ok_or(Error::Invalid("truncated frame"))?;
        out.push(frame);
        bytes = rest;
    }
    Ok(out)
}

pub fn decode_blocks(bytes: &[u8]) -> Result<Vec<Block>> {
    frames(bytes)?.into_iter().map(Block::from_bytes).collect()
}

pub fn encode_blocks(blocks: &[Block]) -> Vec<u8> {
    let mut out = Vec::new();
    for b in blocks {
        put_frame(&mut out, &b.to_bytes());
    }
    out
}

#[cfg(test)]
mod tests;
