//! Sync chain (docs/vault/README.md, "La chaîne"): an append-only log of membership changes and
//! encrypted data, each block hybrid-signed by its author. Pure library: no networking, no storage.
//!
//! Trust anchor: the genesis block is signed by the recovery device, whose id anyone holding the
//! 24 words can recompute. [`Chain::replay`] takes that id and rejects any other genesis, so a
//! server cannot substitute a chain of its own.
//!
//! Epoch keys: each epoch key is wrapped (X-Wing) to every member. Removing a member starts a new
//! epoch whose key is wrapped only to the remaining members, and carries the previous epoch key
//! sealed under the new one, so current members (and devices added later) can read the history
//! while the removed device reads nothing new.
//!
//! The recovery device can never be removed: whatever the other members do, the 24 words can
//! always restore the chain and revoke them.

use crate::{
    DeviceKeys, Error, KEM_PUBLIC_KEY_LEN, KemPublicKey, Key32, Result, SIGNATURE_LEN,
    VERIFYING_KEY_LEN, VerifyingKey, derive_key, open, random_key, seal,
};
use std::collections::BTreeMap;
use zeroize::Zeroizing;

pub const CHAIN_VERSION: u8 = 1;
const SIG_CONTEXT: &[u8] = b"chain/block";
const FINGERPRINT_CONTEXT: &str = "omb/v1 device fingerprint";
const MALFORMED: Error = Error::Invalid("malformed encoding");

/// A device is identified by its fingerprint.
pub type DeviceId = [u8; 32];

// ---------------------------------------------------------------- Device bundle and enrollment

/// Public keys of a device: what the QR fingerprint commits to.
#[derive(Clone, PartialEq)]
pub struct DeviceBundle {
    pub kem: KemPublicKey,
    pub sig: VerifyingKey,
}

impl DeviceBundle {
    pub const LEN: usize = KEM_PUBLIC_KEY_LEN + VERIFYING_KEY_LEN;

    pub fn of(keys: &DeviceKeys) -> Self {
        Self {
            kem: keys.kem.public(),
            sig: keys.sig.verifying_key(),
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = self.kem.to_bytes();
        out.extend_from_slice(&self.sig.to_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != Self::LEN {
            return Err(Error::InvalidKey);
        }
        let (kem, sig) = bytes.split_at(KEM_PUBLIC_KEY_LEN);
        Ok(Self {
            kem: KemPublicKey::from_bytes(kem)?,
            sig: VerifyingKey::from_bytes(sig)?,
        })
    }

    /// Device id, shown in the QR code: BLAKE3 (key-derivation mode) of the public bundle, 32 bytes.
    pub fn fingerprint(&self) -> DeviceId {
        blake3::derive_key(FINGERPRINT_CONTEXT, &self.to_bytes())
    }

    /// Parses a bundle fetched from the untrusted server and checks it against the scanned fingerprint.
    pub fn verify_fetched(bytes: &[u8], fingerprint: &DeviceId) -> Result<Self> {
        let bundle = Self::from_bytes(bytes)?;
        if &bundle.fingerprint() != fingerprint {
            return Err(Error::Invalid(
                "device bundle does not match its fingerprint",
            ));
        }
        Ok(bundle)
    }
}

// ---------------------------------------------------------------- Blocks

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Genesis = 0,
    AddMember = 1,
    RemoveMember = 2,
    Data = 3,
}

impl Kind {
    fn from_u8(b: u8) -> Result<Self> {
        Ok(match b {
            0 => Kind::Genesis,
            1 => Kind::AddMember,
            2 => Kind::RemoveMember,
            3 => Kind::Data,
            _ => return Err(Error::Invalid("unknown block kind")),
        })
    }
}

/// Wire format (big-endian): version u8 | seq u64 | prev_hash [32] | epoch u64 | author [32] |
/// kind u8 | payload_len u32 | payload | signature [SIGNATURE_LEN]. The signature covers everything before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub version: u8,
    pub seq: u64,
    /// BLAKE3 of the previous block's bytes; zero for genesis.
    pub prev_hash: [u8; 32],
    pub epoch: u64,
    pub author: DeviceId,
    pub kind: Kind,
    pub payload: Vec<u8>,
    pub signature: Vec<u8>,
}

impl Block {
    fn draft(seq: u64, prev_hash: [u8; 32], epoch: u64, author: DeviceId, kind: Kind) -> Self {
        Self {
            version: CHAIN_VERSION,
            seq,
            prev_hash,
            epoch,
            author,
            kind,
            payload: Vec::new(),
            signature: Vec::new(),
        }
    }

    /// Everything but payload and signature: the AAD of the block's encrypted parts.
    fn header(&self) -> Vec<u8> {
        let mut h = Vec::with_capacity(82);
        h.push(self.version);
        h.extend_from_slice(&self.seq.to_be_bytes());
        h.extend_from_slice(&self.prev_hash);
        h.extend_from_slice(&self.epoch.to_be_bytes());
        h.extend_from_slice(&self.author);
        h.push(self.kind as u8);
        h
    }

    fn signed_bytes(&self) -> Vec<u8> {
        let mut out = self.header();
        put_bytes(&mut out, &self.payload);
        out
    }

    fn sign(mut self, signer: &DeviceKeys, payload: Vec<u8>) -> Result<Self> {
        self.payload = payload;
        self.signature = signer.sig.sign(SIG_CONTEXT, &self.signed_bytes())?;
        Ok(self)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = self.signed_bytes();
        out.extend_from_slice(&self.signature);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader(bytes);
        let block = Self {
            version: r.u8()?,
            seq: r.u64()?,
            prev_hash: r.id()?,
            epoch: r.u64()?,
            author: r.id()?,
            kind: Kind::from_u8(r.u8()?)?,
            payload: r.bytes()?.to_vec(),
            signature: r.take(SIGNATURE_LEN)?.to_vec(),
        };
        r.end()?;
        Ok(block)
    }

    pub fn hash(&self) -> [u8; 32] {
        *blake3::hash(&self.to_bytes()).as_bytes()
    }
}

// ---------------------------------------------------------------- Epoch key wrapping

/// Epoch key encapsulated to one device.
struct Wrap {
    to: DeviceId,
    kem_ct: Vec<u8>,
    sealed: Vec<u8>,
}

fn wrap_aad(header: &[u8], to: &DeviceId) -> Vec<u8> {
    [header, to].concat()
}

fn wrap_key(key: &Key32, to: &DeviceBundle, header: &[u8]) -> Result<Wrap> {
    let id = to.fingerprint();
    let (kem_ct, ss) = to.kem.encapsulate();
    let kek = derive_key(&*ss, "chain/epoch-key-wrap");
    let sealed = seal(&kek, &**key, &wrap_aad(header, &id))?;
    Ok(Wrap {
        to: id,
        kem_ct,
        sealed,
    })
}

fn unwrap_key(me: &DeviceKeys, w: &Wrap, header: &[u8]) -> Result<Key32> {
    let kek = derive_key(&*me.kem.decapsulate(&w.kem_ct)?, "chain/epoch-key-wrap");
    to_key(&open(&kek, &w.sealed, &wrap_aad(header, &w.to))?)
}

fn to_key(bytes: &[u8]) -> Result<Key32> {
    if bytes.len() != 32 {
        return Err(Error::Decrypt);
    }
    let mut k = Zeroizing::new([0u8; 32]);
    k.copy_from_slice(bytes);
    Ok(k)
}

fn put_wraps(out: &mut Vec<u8>, wraps: &[Wrap]) {
    put_u32(out, wraps.len());
    for w in wraps {
        out.extend_from_slice(&w.to);
        put_bytes(out, &w.kem_ct);
        put_bytes(out, &w.sealed);
    }
}

// ---------------------------------------------------------------- Data records

/// One field change. `value: None` deletes the field.
pub struct Update<'a> {
    pub object: &'a str,
    pub field: &'a str,
    pub value: Option<&'a [u8]>,
}

// ---------------------------------------------------------------- Chain

/// A verified chain, as seen by one device (or by a pure verifier when `me` is `None`).
pub struct Chain {
    anchor: DeviceId,
    members: BTreeMap<DeviceId, DeviceBundle>,
    epoch: u64,
    next_seq: u64,
    head: [u8; 32],
    /// Epoch keys this device can read.
    keys: BTreeMap<u64, Key32>,
    /// Per-field last writer wins in chain order (seq, then position in the block): the server
    /// serializes appends, so the chain is a total order no author can game.
    records: BTreeMap<(String, String), Zeroizing<Vec<u8>>>,
    /// Seqs of blocks addressed to this device that it could not open (see [`Chain::unreadable`]).
    unreadable: Vec<u64>,
}

/// A data block kept until every readable epoch key is known.
struct Pending {
    seq: u64,
    epoch: u64,
    header: Vec<u8>,
    ciphertext: Vec<u8>,
}

impl Chain {
    /// Genesis block: creates the group with the recovery device (author and trust anchor) and
    /// the first device as members, and wraps the epoch-0 key to both.
    pub fn genesis(recovery: &DeviceKeys, first: &DeviceBundle) -> Result<Block> {
        let rec = DeviceBundle::of(recovery);
        let block = Block::draft(0, [0; 32], 0, rec.fingerprint(), Kind::Genesis);
        let header = block.header();
        let key = random_key()?;
        let members = [rec, first.clone()];
        let mut p = Vec::new();
        put_u32(&mut p, members.len());
        for m in &members {
            put_bytes(&mut p, &m.to_bytes());
        }
        let wraps = members
            .iter()
            .map(|m| wrap_key(&key, m, &header))
            .collect::<Result<Vec<_>>>()?;
        put_wraps(&mut p, &wraps);
        block.sign(recovery, p)
    }

    /// Verifies `blocks` from genesis. `anchor` is the recovery device id
    /// (`DeviceBundle::of(&DeviceKeys::recovery(seed)).fingerprint()`), pinned by every device.
    /// `known` is the `(len(), head())` this device persisted after its last successful replay
    /// (`None` on first sync): a chain shorter than it, or not passing through that head, is
    /// rejected, so the server cannot roll a device back to before a removal. Persist the new
    /// `(len(), head())` after every successful replay.
    /// With `me`, also unwraps the epoch keys addressed to it and decrypts the data it can read.
    // ponytail: full replay on every sync, add an incremental `apply` when chains get long.
    pub fn replay(
        anchor: &DeviceId,
        blocks: &[Block],
        known: Option<(u64, [u8; 32])>,
        me: Option<&DeviceKeys>,
    ) -> Result<Self> {
        let me = me.map(|k| (k, DeviceBundle::of(k).fingerprint()));
        let mut chain = Self {
            anchor: *anchor,
            members: BTreeMap::new(),
            epoch: 0,
            next_seq: 0,
            head: [0; 32],
            keys: BTreeMap::new(),
            records: BTreeMap::new(),
            unreadable: Vec::new(),
        };
        let mut pending = Vec::new();
        // prev_keys[e] = (seq, AAD, K_{e-1} sealed under K_e).
        let mut prev_keys = BTreeMap::new();
        for b in blocks {
            chain.apply(b, me.as_ref(), &mut pending, &mut prev_keys)?;
            if let Some((len, head)) = known
                && chain.next_seq == len
                && chain.head != head
            {
                return Err(Error::Invalid("chain forked from the last verified head"));
            }
        }
        if let Some((len, _)) = known
            && chain.next_seq < len
        {
            return Err(Error::Invalid("chain rolled back behind the last verified head"));
        }
        // Below, a part this device cannot open is skipped and flagged, never fatal: the blocks are
        // validly signed by a member, so one bad author must not lock every device out for good.
        // Walk the key chain backwards: K_e opens K_{e-1}.
        for e in (1..=chain.epoch).rev() {
            if chain.keys.contains_key(&(e - 1)) {
                continue;
            }
            let Some(k) = chain.keys.get(&e) else {
                continue;
            };
            let (seq, aad, sealed): &(u64, Vec<u8>, Vec<u8>) = &prev_keys[&e];
            match open(k, sealed, aad).and_then(|prev| to_key(&prev)) {
                Ok(prev) => {
                    chain.keys.insert(e - 1, prev);
                }
                Err(_) => chain.unreadable.push(*seq),
            }
        }
        for p in pending {
            // Epochs without a key (e.g. after this device was removed) stay unread.
            if let Some(k) = chain.keys.get(&p.epoch) {
                match open(k, &p.ciphertext, &p.header).and_then(|pt| parse_record(&pt)) {
                    Ok(fields) => chain.merge(fields),
                    Err(_) => chain.unreadable.push(p.seq),
                }
            }
        }
        chain.unreadable.sort_unstable();
        Ok(chain)
    }

    fn apply(
        &mut self,
        b: &Block,
        me: Option<&(&DeviceKeys, DeviceId)>,
        pending: &mut Vec<Pending>,
        prev_keys: &mut BTreeMap<u64, (u64, Vec<u8>, Vec<u8>)>,
    ) -> Result<()> {
        if b.version != CHAIN_VERSION {
            return Err(Error::Invalid("unsupported block version"));
        }
        if b.seq != self.next_seq {
            return Err(Error::Invalid("unexpected sequence number"));
        }
        if b.prev_hash != self.head {
            return Err(Error::Invalid("previous hash mismatch"));
        }
        let header = b.header();
        let mut r = Reader(&b.payload);
        if b.seq == 0 {
            if b.kind != Kind::Genesis || b.epoch != 0 || b.author != self.anchor {
                return Err(Error::Invalid(
                    "chain does not start with the expected genesis",
                ));
            }
            let n = r.u32()?;
            for _ in 0..n {
                let m = DeviceBundle::from_bytes(r.bytes()?)?;
                if self.members.insert(m.fingerprint(), m).is_some() {
                    return Err(Error::Invalid("duplicate member"));
                }
            }
            let wraps = r.wraps()?;
            r.end()?;
            let author = self.members.get(&b.author).ok_or(Error::Invalid(
                "chain does not start with the expected genesis",
            ))?;
            author
                .sig
                .verify(SIG_CONTEXT, &b.signed_bytes(), &b.signature)?;
            self.check_wraps(&wraps)?;
            self.take_key(0, &wraps, &header, me)?;
        } else {
            let author = self
                .members
                .get(&b.author)
                .ok_or(Error::Invalid("author is not a member"))?;
            author
                .sig
                .verify(SIG_CONTEXT, &b.signed_bytes(), &b.signature)?;
            let expected_epoch = match b.kind {
                Kind::RemoveMember => self.epoch + 1,
                _ => self.epoch,
            };
            if b.epoch != expected_epoch {
                return Err(Error::Invalid("stale or future epoch"));
            }
            match b.kind {
                Kind::Genesis => return Err(Error::Invalid("genesis after the first block")),
                Kind::AddMember => {
                    let m = DeviceBundle::from_bytes(r.bytes()?)?;
                    let wraps = r.wraps()?;
                    r.end()?;
                    let id = m.fingerprint();
                    if self.members.insert(id, m).is_some() {
                        return Err(Error::Invalid("already a member"));
                    }
                    // Wrapped to the new device only: the others already hold the key.
                    if wraps.len() != 1 || wraps[0].to != id {
                        return Err(Error::Invalid(
                            "epoch key must be wrapped to the new member",
                        ));
                    }
                    self.take_key(self.epoch, &wraps, &header, me)?;
                }
                Kind::RemoveMember => {
                    let removed = r.id()?;
                    let wraps = r.wraps()?;
                    let sealed_prev = r.bytes()?.to_vec();
                    r.end()?;
                    if removed == self.anchor {
                        return Err(Error::Invalid("the recovery device cannot be removed"));
                    }
                    // The anchor stays, so the group is never empty.
                    if self.members.remove(&removed).is_none() {
                        return Err(Error::Invalid("not a member"));
                    }
                    self.check_wraps(&wraps)?;
                    self.epoch += 1;
                    prev_keys.insert(self.epoch, (b.seq, header.clone(), sealed_prev));
                    self.take_key(self.epoch, &wraps, &header, me)?;
                }
                Kind::Data => pending.push(Pending {
                    seq: b.seq,
                    epoch: b.epoch,
                    header,
                    ciphertext: b.payload.clone(),
                }),
            }
        }
        self.head = b.hash();
        self.next_seq += 1;
        Ok(())
    }

    /// A new epoch key must reach exactly the current members, once each.
    fn check_wraps(&self, wraps: &[Wrap]) -> Result<()> {
        let mut to: Vec<_> = wraps.iter().map(|w| w.to).collect();
        to.sort_unstable();
        if !to.iter().eq(self.members.keys()) {
            return Err(Error::Invalid(
                "epoch key must be wrapped to exactly the members",
            ));
        }
        Ok(())
    }

    /// A wrap this device cannot open is flagged in `unreadable`, not fatal (see `replay`).
    fn take_key(
        &mut self,
        epoch: u64,
        wraps: &[Wrap],
        header: &[u8],
        me: Option<&(&DeviceKeys, DeviceId)>,
    ) -> Result<()> {
        if let Some((keys, id)) = me
            && let Some(w) = wraps.iter().find(|w| &w.to == id)
        {
            match unwrap_key(keys, w, header) {
                Ok(k) => {
                    self.keys.insert(epoch, k);
                }
                // `apply` bumps `next_seq` last: it is still this block's seq.
                Err(_) => self.unreadable.push(self.next_seq),
            }
        }
        Ok(())
    }

    /// Applies a record parsed whole by [`parse_record`], so a malformed one changes nothing.
    /// Called in chain order: the later write wins.
    fn merge(&mut self, fields: Vec<Field>) {
        for (object, field, value) in fields {
            match value {
                Some(v) => self.records.insert((object, field), v),
                None => self.records.remove(&(object, field)),
            };
        }
    }

    /// Pure verifier (a chain from `replay` with `me = None`): checks one more block on top, so
    /// a holder of no secret (the server) can refuse a forged block without replaying everything.
    /// On error the chain is left half-applied: drop it and replay.
    pub fn verify_next(&mut self, b: &Block) -> Result<()> {
        if !self.keys.is_empty() {
            return Err(Error::Invalid("verify_next is for a pure verifier"));
        }
        self.apply(b, None, &mut Vec::new(), &mut BTreeMap::new())
    }

    // ------------------------------------------------------------ Writing (returns the next block)

    fn current_key(&self) -> Result<&Key32> {
        self.keys
            .get(&self.epoch)
            .ok_or(Error::Invalid("no key for the current epoch"))
    }

    fn next(&self, me: &DeviceKeys, epoch: u64, kind: Kind) -> Block {
        let author = DeviceBundle::of(me).fingerprint();
        Block::draft(self.next_seq, self.head, epoch, author, kind)
    }

    /// Adds a device whose bundle was checked with [`DeviceBundle::verify_fetched`].
    pub fn add_member(&self, me: &DeviceKeys, new: &DeviceBundle) -> Result<Block> {
        let key = self.current_key()?;
        let block = self.next(me, self.epoch, Kind::AddMember);
        let mut p = Vec::new();
        put_bytes(&mut p, &new.to_bytes());
        put_wraps(&mut p, &[wrap_key(key, new, &block.header())?]);
        block.sign(me, p)
    }

    /// Removes a device and starts a new epoch whose key only the remaining members receive.
    pub fn remove_member(&self, me: &DeviceKeys, removed: &DeviceId) -> Result<Block> {
        if removed == &self.anchor {
            return Err(Error::Invalid("the recovery device cannot be removed"));
        }
        let old = self.current_key()?;
        let new = random_key()?;
        let block = self.next(me, self.epoch + 1, Kind::RemoveMember);
        let header = block.header();
        let wraps = self
            .members
            .iter()
            .filter(|(id, _)| *id != removed)
            .map(|(_, m)| wrap_key(&new, m, &header))
            .collect::<Result<Vec<_>>>()?;
        let mut p = removed.to_vec();
        put_wraps(&mut p, &wraps);
        put_bytes(&mut p, &seal(&new, &**old, &header)?);
        block.sign(me, p)
    }

    /// Data block with these field updates. Its place in the chain decides which write wins.
    pub fn write(&self, me: &DeviceKeys, updates: &[Update]) -> Result<Block> {
        // The record's u64 header (formerly a Lamport clock) is kept for format compatibility and
        // ignored on read; it carries the block's seq.
        self.write_at(me, self.next_seq, updates)
    }

    /// Data block re-writing every current field under the current epoch key: posted right after a
    /// removal ("rechiffrement"), so the current state never needs an older epoch key to be read.
    // ponytail: one block for the whole state, split it if the synced state nears the server's
    // 1 MiB block limit.
    pub fn snapshot(&self, me: &DeviceKeys) -> Result<Block> {
        let updates: Vec<Update> = self
            .records()
            .map(|(object, field, value)| Update { object, field, value: Some(value) })
            .collect();
        self.write(me, &updates)
    }

    fn write_at(&self, me: &DeviceKeys, clock: u64, updates: &[Update]) -> Result<Block> {
        let key = self.current_key()?;
        let block = self.next(me, self.epoch, Kind::Data);
        // Sized up front: a reallocation would leave an unwiped copy of the values behind.
        let len = 12
            + updates
                .iter()
                .map(|u| 13 + u.object.len() + u.field.len() + u.value.map_or(0, |v| 4 + v.len()))
                .sum::<usize>();
        let mut pt = Zeroizing::new(Vec::with_capacity(len));
        pt.extend_from_slice(&clock.to_be_bytes());
        put_u32(&mut pt, updates.len());
        for u in updates {
            put_bytes(&mut pt, u.object.as_bytes());
            put_bytes(&mut pt, u.field.as_bytes());
            match u.value {
                None => pt.push(0),
                Some(v) => {
                    pt.push(1);
                    put_bytes(&mut pt, v);
                }
            }
        }
        let ct = seal(key, &pt, &block.header())?;
        block.sign(me, ct)
    }

    // ------------------------------------------------------------ Reading

    /// Current value of a field, `None` if never set or deleted.
    pub fn get(&self, object: &str, field: &str) -> Option<&[u8]> {
        self.records
            .get(&(object.to_owned(), field.to_owned()))
            .map(|v| v.as_slice())
    }

    pub fn is_member(&self, id: &DeviceId) -> bool {
        self.members.contains_key(id)
    }

    /// Current member ids, sorted.
    pub fn members(&self) -> impl Iterator<Item = &DeviceId> {
        self.members.keys()
    }

    /// The recovery device id this chain was verified against.
    pub fn anchor(&self) -> &DeviceId {
        &self.anchor
    }

    /// Every field currently set: (object, field, value).
    pub fn records(&self) -> impl Iterator<Item = (&str, &str, &[u8])> {
        self.records
            .iter()
            .map(|((o, f), v)| (o.as_str(), f.as_str(), v.as_slice()))
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Whether this device holds the key of `epoch`.
    pub fn can_read(&self, epoch: u64) -> bool {
        self.keys.contains_key(&epoch)
    }

    /// Hash of the last block: what devices compare to detect a server withholding blocks.
    pub fn head(&self) -> [u8; 32] {
        self.head
    }

    pub fn len(&self) -> u64 {
        self.next_seq
    }

    pub fn is_empty(&self) -> bool {
        self.next_seq == 0
    }

    /// Seqs of validly signed blocks whose parts addressed to this device did not open (bad wrap,
    /// sealed previous key or data). Their author is faulty or hostile: remove it and re-key.
    // ponytail: a wrap of a wrong but well-formed key is not detected here (only its data blocks
    // land in this list); add a signed epoch-key commitment to the block format to catch it.
    pub fn unreadable(&self) -> &[u64] {
        &self.unreadable
    }
}

type Field = (String, String, Option<Zeroizing<Vec<u8>>>);

/// Decrypted data block: an ignored u64 (see [`Chain::write`]), then the field updates.
fn parse_record(plaintext: &[u8]) -> Result<Vec<Field>> {
    let mut r = Reader(plaintext);
    r.u64()?;
    let mut fields = Vec::new();
    for _ in 0..r.u32()? {
        let object = r.string()?;
        let field = r.string()?;
        let value = match r.u8()? {
            0 => None,
            1 => Some(Zeroizing::new(r.bytes()?.to_vec())),
            _ => return Err(MALFORMED),
        };
        fields.push((object, field, value));
    }
    r.end()?;
    Ok(fields)
}

// ---------------------------------------------------------------- Canonical binary encoding

fn put_u32(out: &mut Vec<u8>, n: usize) {
    let n = u32::try_from(n).expect("field shorter than 4 GiB");
    out.extend_from_slice(&n.to_be_bytes());
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len());
    out.extend_from_slice(b);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(MALFORMED);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn id(&mut self) -> Result<[u8; 32]> {
        Ok(self.take(32)?.try_into().unwrap())
    }

    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    fn string(&mut self) -> Result<String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| MALFORMED)
    }

    fn wraps(&mut self) -> Result<Vec<Wrap>> {
        let n = self.u32()?;
        let mut out = Vec::new();
        for _ in 0..n {
            out.push(Wrap {
                to: self.id()?,
                kem_ct: self.bytes()?.to_vec(),
                sealed: self.bytes()?.to_vec(),
            });
        }
        Ok(out)
    }

    /// Canonical: no trailing bytes.
    fn end(self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(MALFORMED)
        }
    }
}

#[cfg(test)]
mod tests;
