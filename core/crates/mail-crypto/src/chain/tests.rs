use super::*;
use crate::{seed_to_words, words_to_seed};

struct Group {
    seed: Key32,
    recovery: DeviceKeys,
    anchor: DeviceId,
    a: DeviceKeys,
    b: DeviceKeys,
    blocks: Vec<Block>,
}

fn id(k: &DeviceKeys) -> DeviceId {
    DeviceBundle::of(k).fingerprint()
}

fn set<'a>(object: &'a str, field: &'a str, value: &'a [u8]) -> Update<'a> {
    Update {
        object,
        field,
        value: Some(value),
    }
}

impl Group {
    /// Genesis(recovery, A), A writes, A adds B.
    fn new() -> Self {
        let seed = random_key().unwrap();
        let recovery = DeviceKeys::recovery(&seed);
        let anchor = id(&recovery);
        let a = DeviceKeys::generate().unwrap();
        let b = DeviceKeys::generate().unwrap();
        let mut g = Self {
            seed,
            recovery,
            anchor,
            a,
            b,
            blocks: vec![],
        };
        g.blocks
            .push(Chain::genesis(&g.recovery, &DeviceBundle::of(&g.a)).unwrap());
        let block = g
            .view(&g.a)
            .write(&g.a, &[set("acct1", "password", b"hunter2")])
            .unwrap();
        g.blocks.push(block);
        let block = g
            .view(&g.a)
            .add_member(&g.a, &DeviceBundle::of(&g.b))
            .unwrap();
        g.blocks.push(block);
        g
    }

    fn view(&self, me: &DeviceKeys) -> Chain {
        Chain::replay(&self.anchor, &self.blocks, None, Some(me)).unwrap()
    }

    fn verify(&self, blocks: &[Block]) -> Result<Chain> {
        Chain::replay(&self.anchor, blocks, None, None)
    }
}

fn invalid(r: Result<Chain>) -> &'static str {
    match r {
        Err(Error::Invalid(m)) => m,
        Err(e) => panic!("unexpected error {e:?}"),
        Ok(_) => panic!("chain accepted"),
    }
}

#[test]
fn happy_path() {
    let mut g = Group::new();
    let b_view = g.view(&g.b);
    assert_eq!(b_view.get("acct1", "password"), Some(&b"hunter2"[..]));
    assert!(b_view.is_member(&id(&g.b)) && b_view.is_member(&g.anchor));

    // B overwrites one field, A sets another; the later block wins per field.
    let blk = b_view
        .write(&g.b, &[set("acct1", "password", b"newpass")])
        .unwrap();
    g.blocks.push(blk);
    let blk = g
        .view(&g.a)
        .write(&g.a, &[set("acct1", "host", b"imap.example")])
        .unwrap();
    g.blocks.push(blk);
    let a_view = g.view(&g.a);
    assert_eq!(a_view.get("acct1", "password"), Some(&b"newpass"[..]));
    assert_eq!(a_view.get("acct1", "host"), Some(&b"imap.example"[..]));

    // The clock a block carries is ignored: one with an old clock, appended later, still wins.
    let blk = a_view
        .write_at(
            &g.a,
            1,
            &[
                set("acct1", "password", b"old"),
                set("acct1", "port", b"993"),
            ],
        )
        .unwrap();
    g.blocks.push(blk);
    // Delete.
    let blk = g
        .view(&g.a)
        .write(
            &g.a,
            &[Update {
                object: "acct1",
                field: "host",
                value: None,
            }],
        )
        .unwrap();
    g.blocks.push(blk);
    let v = g.view(&g.b);
    assert_eq!(v.get("acct1", "password"), Some(&b"old"[..]));
    assert_eq!(v.get("acct1", "port"), Some(&b"993"[..]));
    assert_eq!(v.get("acct1", "host"), None);

    // Wire round trip; a pure verifier agrees on the head.
    let decoded: Vec<Block> = g
        .blocks
        .iter()
        .map(|b| Block::from_bytes(&b.to_bytes()).unwrap())
        .collect();
    assert_eq!(decoded, g.blocks);
    let verifier = g.verify(&decoded).unwrap();
    assert_eq!(verifier.head(), v.head());
    assert_eq!(verifier.len(), g.blocks.len() as u64);
    assert!(!verifier.can_read(0));
    assert_eq!(verifier.get("acct1", "password"), None);
}

#[test]
fn forged_clock_cannot_pin_a_value() {
    let mut g = Group::new();
    // B, hostile, stamps its write with the largest clock (formerly pinned forever, and made
    // every later `clock + 1` overflow).
    let blk = g
        .view(&g.b)
        .write_at(&g.b, u64::MAX, &[set("s", "theme", b"evil")])
        .unwrap();
    g.blocks.push(blk);
    assert_eq!(g.view(&g.a).get("s", "theme"), Some(&b"evil"[..]));
    let blk = g.view(&g.a).write(&g.a, &[set("s", "theme", b"a")]).unwrap();
    g.blocks.push(blk);
    assert_eq!(g.view(&g.a).get("s", "theme"), Some(&b"a"[..]));
    assert_eq!(g.view(&g.b).get("s", "theme"), Some(&b"a"[..]));
    // Within one block, the later update of a field wins.
    let blk = g
        .view(&g.a)
        .write(&g.a, &[set("s", "x", b"1"), set("s", "x", b"2")])
        .unwrap();
    g.blocks.push(blk);
    assert_eq!(g.view(&g.b).get("s", "x"), Some(&b"2"[..]));
}

#[test]
fn recovery_device_cannot_be_removed() {
    let mut g = Group::new();
    // B (any member) cannot remove the anchor: refused when built and when verified.
    let b_view = g.view(&g.b);
    assert_eq!(
        b_view.remove_member(&g.b, &g.anchor).err(),
        Some(Error::Invalid("the recovery device cannot be removed"))
    );
    let forged = hostile_remove(&b_view, &g.b, &g.anchor, None, false);
    let mut blocks = g.blocks.clone();
    blocks.push(forged);
    assert_eq!(invalid(g.verify(&blocks)), "the recovery device cannot be removed");

    // B may remove A, and writes under the new epoch...
    let blk = b_view.remove_member(&g.b, &id(&g.a)).unwrap();
    g.blocks.push(blk);
    let blk = g.view(&g.b).write(&g.b, &[set("acct1", "password", b"taken")]).unwrap();
    g.blocks.push(blk);
    // ...but the 24 words still restore everything and revoke B.
    let recovery = DeviceKeys::recovery(&words_to_seed(&seed_to_words(&g.seed)).unwrap());
    let rec_view = Chain::replay(&g.anchor, &g.blocks, None, Some(&recovery)).unwrap();
    assert!(rec_view.is_member(&g.anchor) && rec_view.can_read(1));
    let c = DeviceKeys::generate().unwrap();
    g.blocks.push(rec_view.add_member(&recovery, &DeviceBundle::of(&c)).unwrap());
    let blk = g.view(&c).remove_member(&c, &id(&g.b)).unwrap();
    g.blocks.push(blk);
    let c_view = g.view(&c);
    assert!(!c_view.is_member(&id(&g.b)) && c_view.can_read(0) && c_view.can_read(2));
    assert_eq!(c_view.get("acct1", "password"), Some(&b"taken"[..]));
    let b_view = g.view(&g.b);
    assert!(!b_view.can_read(2));
}

#[test]
fn incremental_verifier_matches_replay() {
    let mut g = Group::new();
    let blk = g.view(&g.a).remove_member(&g.a, &id(&g.b)).unwrap();
    g.blocks.push(blk);
    let mut v = g.verify(&g.blocks[..2]).unwrap();
    for b in &g.blocks[2..] {
        v.verify_next(b).unwrap();
    }
    assert_eq!((v.len(), v.head()), (g.blocks.len() as u64, g.verify(&g.blocks).unwrap().head()));
    let mut forged = g.blocks[1].clone();
    forged.seq = v.len();
    forged.prev_hash = v.head();
    assert_eq!(v.verify_next(&forged), Err(Error::BadSignature));
    // Not for a device view: its key chain would be lost.
    assert!(g.view(&g.a).verify_next(&g.blocks[0]).is_err());
}

#[test]
fn enrollment_fingerprint() {
    let k = DeviceKeys::generate().unwrap();
    let bundle = DeviceBundle::of(&k);
    let fp = bundle.fingerprint();
    let bytes = bundle.to_bytes();
    assert!(DeviceBundle::verify_fetched(&bytes, &fp).is_ok());
    let other = DeviceBundle::of(&DeviceKeys::generate().unwrap()).to_bytes();
    assert!(DeviceBundle::verify_fetched(&other, &fp).is_err());
    let mut tampered = bytes.clone();
    tampered[KEM_PUBLIC_KEY_LEN + 40] ^= 1; // inside the ML-DSA key
    assert!(DeviceBundle::verify_fetched(&tampered, &fp).is_err());
    assert!(DeviceBundle::verify_fetched(&bytes[1..], &fp).is_err());
}

#[test]
fn rejects_bad_signature() {
    let g = Group::new();
    let mut blocks = g.blocks.clone();
    blocks[1].signature[10] ^= 1; // Ed25519 half
    assert_eq!(g.verify(&blocks).err(), Some(Error::BadSignature));
    let mut blocks = g.blocks.clone();
    blocks[1].signature[SIGNATURE_LEN - 10] ^= 1; // ML-DSA half
    assert_eq!(g.verify(&blocks).err(), Some(Error::BadSignature));
    let mut blocks = g.blocks.clone();
    blocks[1].payload[30] ^= 1; // ciphertext is signed too
    assert_eq!(g.verify(&blocks).err(), Some(Error::BadSignature));
    let mut blocks = g.blocks.clone();
    blocks[0].payload[30] ^= 1; // genesis bundle swapped: author key changes
    assert!(g.verify(&blocks).is_err());
}

#[test]
fn rejects_wrong_genesis() {
    let g = Group::new();
    // A genesis not signed by the pinned recovery device (e.g. forged by the server).
    let forged = Chain::genesis(&g.a, &DeviceBundle::of(&g.b)).unwrap();
    assert_eq!(
        invalid(g.verify(&[forged])),
        "chain does not start with the expected genesis"
    );
    // Chain not starting at genesis.
    assert_eq!(
        invalid(g.verify(&g.blocks[1..])),
        "unexpected sequence number"
    );
}

#[test]
fn rejects_non_member_author() {
    let g = Group::new();
    let outsider = DeviceKeys::generate().unwrap();
    let a_view = g.view(&g.a);
    // Outsider forges a data block (it cannot know the epoch key, so any payload).
    let blk = a_view
        .next(&outsider, 0, Kind::Data)
        .sign(&outsider, vec![0; 64])
        .unwrap();
    let mut blocks = g.blocks.clone();
    blocks.push(blk);
    assert_eq!(invalid(g.verify(&blocks)), "author is not a member");
}

#[test]
fn rejects_seq_gap_reorder_and_prev_hash() {
    let g = Group::new();
    let mut gap = g.blocks.clone();
    gap.remove(1);
    assert_eq!(invalid(g.verify(&gap)), "unexpected sequence number");

    let mut reordered = g.blocks.clone();
    reordered.swap(1, 2);
    assert_eq!(invalid(g.verify(&reordered)), "unexpected sequence number");

    // Correct seq, correctly signed, but linked to the wrong parent.
    let a_view = Chain::replay(&g.anchor, &g.blocks[..2], None, Some(&g.a)).unwrap();
    let mut blk = a_view.write(&g.a, &[set("x", "y", b"z")]).unwrap();
    blk.seq = 3;
    let blk = blk.clone().sign(&g.a, blk.payload).unwrap();
    let mut blocks = g.blocks.clone();
    blocks.push(blk);
    assert_eq!(invalid(g.verify(&blocks)), "previous hash mismatch");

    // Malformed bytes.
    let mut bytes = g.blocks[1].to_bytes();
    bytes.push(0);
    assert!(Block::from_bytes(&bytes).is_err());
    assert!(Block::from_bytes(&bytes[..bytes.len() - 2]).is_err());
}

#[test]
fn removal_revokes_and_rejects_stale_epoch() {
    let mut g = Group::new();
    let a_view = g.view(&g.a);
    let k0 = Zeroizing::new(**a_view.current_key().unwrap());
    let blk = a_view.remove_member(&g.a, &id(&g.b)).unwrap();
    g.blocks.push(blk);
    let blk = g
        .view(&g.a)
        .write(&g.a, &[set("acct1", "password", b"rotated")])
        .unwrap();
    g.blocks.push(blk);

    // A reads the new epoch; B (removed) verifies the chain but cannot read it.
    let a_view = g.view(&g.a);
    assert_eq!(a_view.epoch(), 1);
    assert_eq!(a_view.get("acct1", "password"), Some(&b"rotated"[..]));
    let b_view = g.view(&g.b);
    assert!(!b_view.is_member(&id(&g.b)));
    assert!(b_view.can_read(0) && !b_view.can_read(1));
    assert_eq!(b_view.get("acct1", "password"), Some(&b"hunter2"[..]));
    assert_eq!(
        b_view.write(&g.b, &[set("a", "b", b"c")]).err(),
        Some(Error::Invalid("no key for the current epoch"))
    );
    // No wrap of the new epoch key exists for B.
    let mut r = Reader(&g.blocks[3].payload);
    r.id().unwrap();
    assert!(r.wraps().unwrap().iter().all(|w| w.to != id(&g.b)));

    // B, removed, still signs a block with the old key: rejected.
    let blk = a_view.next(&g.b, 0, Kind::Data);
    let ct = seal(&k0, b"evil", &blk.header()).unwrap();
    let blk = blk.sign(&g.b, ct).unwrap();
    let mut blocks = g.blocks.clone();
    blocks.push(blk);
    assert_eq!(invalid(g.verify(&blocks)), "author is not a member");

    // A member writing under the stale epoch: rejected.
    let blk = a_view.next(&g.a, 0, Kind::Data);
    let ct = seal(&k0, b"stale", &blk.header()).unwrap();
    let blk = blk.sign(&g.a, ct).unwrap();
    let mut blocks = g.blocks.clone();
    blocks.push(blk);
    assert_eq!(invalid(g.verify(&blocks)), "stale or future epoch");

    // Removing a device that is not a member.
    let blk = a_view.remove_member(&g.a, &id(&g.b));
    assert!(blk.is_ok()); // built, but the verifier refuses it
    let mut blocks = g.blocks.clone();
    blocks.push(blk.unwrap());
    assert_eq!(invalid(g.verify(&blocks)), "not a member");
}

#[test]
fn recovery_seed_rebuilds_access() {
    let mut g = Group::new();
    let blk = g.view(&g.a).remove_member(&g.a, &id(&g.b)).unwrap();
    g.blocks.push(blk);
    let blk = g
        .view(&g.a)
        .write(&g.a, &[set("acct2", "password", b"epoch1")])
        .unwrap();
    g.blocks.push(blk);

    // All devices lost: only the 24 words remain.
    let words = seed_to_words(&g.seed);
    let recovery = DeviceKeys::recovery(&words_to_seed(&words).unwrap());
    let anchor = id(&recovery);
    assert_eq!(anchor, g.anchor);
    let rec_view = Chain::replay(&anchor, &g.blocks, None, Some(&recovery)).unwrap();
    assert_eq!(rec_view.get("acct1", "password"), Some(&b"hunter2"[..]));
    assert_eq!(rec_view.get("acct2", "password"), Some(&b"epoch1"[..]));

    // The recovery device enrolls a fresh device, which reads the whole history
    // (epoch 1 directly, epoch 0 through the backward key chain) and can write.
    let c = DeviceKeys::generate().unwrap();
    let blk = rec_view
        .add_member(&recovery, &DeviceBundle::of(&c))
        .unwrap();
    g.blocks.push(blk);
    let c_view = g.view(&c);
    assert!(c_view.can_read(0) && c_view.can_read(1));
    assert_eq!(c_view.get("acct1", "password"), Some(&b"hunter2"[..]));
    assert_eq!(c_view.get("acct2", "password"), Some(&b"epoch1"[..]));
    let blk = c_view
        .write(&c, &[set("acct2", "password", b"by-c")])
        .unwrap();
    g.blocks.push(blk);
    assert_eq!(g.view(&g.a).get("acct2", "password"), Some(&b"by-c"[..]));
}

#[test]
fn rejects_rollback_and_fork_behind_known_head() {
    let mut g = Group::new();
    // B persisted (len, head) after its last sync.
    let b_view = g.view(&g.b);
    let known = Some((b_view.len(), b_view.head()));

    // Server serves a prefix: rejected.
    assert_eq!(
        invalid(Chain::replay(&g.anchor, &g.blocks[..2], known, Some(&g.b))),
        "chain rolled back behind the last verified head"
    );
    // Server serves a fork at the known length: rejected.
    let fork = Chain::replay(&g.anchor, &g.blocks[..2], None, Some(&g.a))
        .unwrap()
        .write(&g.a, &[set("x", "y", b"z")])
        .unwrap();
    let mut forked = g.blocks[..2].to_vec();
    forked.push(fork);
    assert_eq!(
        invalid(Chain::replay(&g.anchor, &forked, known, Some(&g.b))),
        "chain forked from the last verified head"
    );
    // Same chain or a longer one: accepted.
    assert!(Chain::replay(&g.anchor, &g.blocks, known, Some(&g.b)).is_ok());

    // The finding's scenario: A removes B; a device that saw the removal cannot be served the
    // pre-removal chain (where it would keep writing under the key B still holds).
    let blk = g.view(&g.a).remove_member(&g.a, &id(&g.b)).unwrap();
    g.blocks.push(blk);
    let a_view = g.view(&g.a);
    let known = Some((a_view.len(), a_view.head()));
    assert!(Chain::replay(&g.anchor, &g.blocks, known, Some(&g.a)).is_ok());
    assert!(Chain::replay(&g.anchor, &g.blocks[..3], known, Some(&g.a)).is_err());
}

/// `remove_member` as a hostile member could build it: a corrupted wrap for `bad_wrap_to`,
/// and garbage instead of the sealed previous key when `bad_prev`.
fn hostile_remove(
    view: &Chain,
    me: &DeviceKeys,
    removed: &DeviceId,
    bad_wrap_to: Option<DeviceId>,
    bad_prev: bool,
) -> Block {
    let old = view.current_key().unwrap();
    let new = random_key().unwrap();
    let block = view.next(me, view.epoch + 1, Kind::RemoveMember);
    let header = block.header();
    let mut wraps: Vec<Wrap> = view
        .members
        .iter()
        .filter(|(id, _)| *id != removed)
        .map(|(_, m)| wrap_key(&new, m, &header).unwrap())
        .collect();
    for w in &mut wraps {
        if Some(w.to) == bad_wrap_to {
            w.sealed[0] ^= 1;
        }
    }
    let mut p = removed.to_vec();
    put_wraps(&mut p, &wraps);
    let sealed_prev = if bad_prev {
        vec![0; 72]
    } else {
        seal(&new, &**old, &header).unwrap()
    };
    put_bytes(&mut p, &sealed_prev);
    block.sign(me, p).unwrap()
}

#[test]
fn hostile_member_cannot_lock_others_out() {
    let mut g = Group::new();
    let a_view = g.view(&g.a);
    let k0 = Zeroizing::new(**a_view.current_key().unwrap());

    // seq 3: data that does not decrypt.
    let blk = a_view.next(&g.a, 0, Kind::Data).sign(&g.a, vec![0; 64]).unwrap();
    g.blocks.push(blk);
    // seq 4: decrypts, but the record is truncated after a valid first field.
    let blk = g.view(&g.a).next(&g.a, 0, Kind::Data);
    let mut pt = 100u64.to_be_bytes().to_vec();
    put_u32(&mut pt, 2);
    put_bytes(&mut pt, b"acct1");
    put_bytes(&mut pt, b"password");
    pt.push(1);
    put_bytes(&mut pt, b"evil");
    let ct = seal(&k0, &pt, &blk.header()).unwrap();
    g.blocks.push(blk.sign(&g.a, ct).unwrap());
    // seq 5: honest write by B on top.
    let blk = g.view(&g.b).write(&g.b, &[set("acct1", "host", b"imap.b")]).unwrap();
    g.blocks.push(blk);

    let b_view = g.view(&g.b);
    assert_eq!(b_view.unreadable(), &[3, 4]);
    assert_eq!(b_view.get("acct1", "password"), Some(&b"hunter2"[..]), "partial record applied");
    assert_eq!(b_view.get("acct1", "host"), Some(&b"imap.b"[..]));

    // seq 6: A adds C; seq 7: A removes C with a corrupted wrap for B.
    let c = DeviceKeys::generate().unwrap();
    let blk = g.view(&g.a).add_member(&g.a, &DeviceBundle::of(&c)).unwrap();
    g.blocks.push(blk);
    let blk = hostile_remove(&g.view(&g.a), &g.a, &id(&c), Some(id(&g.b)), false);
    g.blocks.push(blk);
    let b_view = g.view(&g.b);
    assert_eq!(b_view.unreadable(), &[3, 4, 7]);
    assert!(b_view.can_read(0) && !b_view.can_read(1));
    assert!(g.view(&g.a).can_read(1));
}

#[test]
fn bad_sealed_previous_key_only_hides_old_epochs() {
    let mut g = Group::new();
    // seq 3: A removes B, sealing garbage instead of K_0; seq 4: A writes under K_1.
    let blk = hostile_remove(&g.view(&g.a), &g.a, &id(&g.b), None, true);
    g.blocks.push(blk);
    let blk = g.view(&g.a).write(&g.a, &[set("acct2", "password", b"epoch1")]).unwrap();
    g.blocks.push(blk);
    // seq 5: D joins and must walk the key chain back.
    let d = DeviceKeys::generate().unwrap();
    let blk = g.view(&g.a).add_member(&g.a, &DeviceBundle::of(&d)).unwrap();
    g.blocks.push(blk);

    let d_view = g.view(&d);
    assert_eq!(d_view.unreadable(), &[3]);
    assert!(d_view.can_read(1) && !d_view.can_read(0));
    assert_eq!(d_view.get("acct2", "password"), Some(&b"epoch1"[..]));
    assert!(g.view(&g.a).unreadable().is_empty());
}

#[test]
fn snapshot_after_removal_needs_only_the_new_epoch_key() {
    let mut g = Group::new();
    let blk = g.view(&g.a).write(&g.a, &[set("settings", "theme", b"dark")]).unwrap();
    g.blocks.push(blk);
    let blk = g.view(&g.a).remove_member(&g.a, &id(&g.b)).unwrap();
    g.blocks.push(blk);
    let a_view = g.view(&g.a);
    let snapshot = a_view.snapshot(&g.a).unwrap();
    assert_eq!(snapshot.epoch, 1);
    // Opened with the epoch-1 key alone: the whole current state is there.
    let plaintext = open(a_view.current_key().unwrap(), &snapshot.payload, &snapshot.header()).unwrap();
    let fields = parse_record(&plaintext).unwrap();
    let state: Vec<_> = fields.iter().map(|(o, f, v)| (o.as_str(), f.as_str(), v.as_deref().unwrap().as_slice())).collect();
    assert_eq!(state, a_view.records().collect::<Vec<_>>());
    assert_eq!(state.len(), 2);
    g.blocks.push(snapshot);
    // Valid for every verifier; B, removed, holds no key that opens it.
    assert!(g.verify(&g.blocks).is_ok());
    let b_view = g.view(&g.b);
    assert!(!b_view.can_read(1) && b_view.unreadable().is_empty());
    assert_eq!(g.view(&g.a).get("settings", "theme"), Some(&b"dark"[..]));
}
