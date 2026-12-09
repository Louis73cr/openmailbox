use super::*;

const KEY: [u8; 32] = [7; 32];

/// The server: appends only at the next seq.
fn post(server: &mut Vec<Block>, block: &Block) {
    assert_eq!(block.seq, server.len() as u64);
    server.push(block.clone());
}

/// Pull: everything the device does not hold yet.
fn pull(device: &mut Device, server: &[Block], now: u64) -> Result<()> {
    device.accept(server[device.len() as usize..].to_vec(), now)
}

fn set<'a>(object: &'a str, field: &'a str, value: &'a [u8]) -> Update<'a> {
    Update { object, field, value: Some(value) }
}

#[test]
fn create_enroll_restore_revoke() {
    let mut server = Vec::new();
    let mut a = Device::new().unwrap();
    let (words, genesis) = a.create().unwrap();
    assert_eq!(words.split_whitespace().count(), 24);
    post(&mut server, &genesis);
    pull(&mut a, &server, 10).unwrap();
    assert!(a.is_member() && a.verified_at() == 10);
    post(&mut server, &a.write(&[set("account/x@y.fr", "password", b"pw1")]).unwrap());
    pull(&mut a, &server, 11).unwrap();

    // QR enrollment: B shows (rendezvous, fingerprint), A fetches the bundle and checks it.
    let mut b = Device::new().unwrap();
    let qr = qr_text(&new_rendezvous().unwrap(), &b.fingerprint());
    let (_, fp) = parse_qr(&qr).unwrap();
    let other = Device::new().unwrap();
    assert!(a.add_device(&fp, &other.bundle()).is_err(), "substituted bundle");
    post(&mut server, &a.add_device(&fp, &b.bundle()).unwrap());
    pull(&mut b, &server, 12).unwrap();
    assert!(b.is_member());
    assert_eq!(chain_code(b.chain().unwrap().anchor()), chain_code(a.chain().unwrap().anchor()));
    assert_eq!(b.chain().unwrap().get("account/x@y.fr", "password"), Some(&b"pw1"[..]));

    // A device that is not listed pins nothing.
    let mut stranger = Device::new().unwrap();
    pull(&mut stranger, &server, 12).unwrap();
    assert!(stranger.chain().is_none() && stranger.is_empty());

    // Restore from the 24 words on a new device C.
    let mut c = Device::new().unwrap();
    assert!(c.restore("abandon abandon", &server).is_err());
    let block = c.restore(&words, &server).unwrap();
    post(&mut server, &block);
    c.accept(server.clone(), 13).unwrap();
    assert!(c.is_member());
    assert_eq!(c.chain().unwrap().get("account/x@y.fr", "password"), Some(&b"pw1"[..]));

    // A revokes B: B stays pinned, is no longer a member and reads nothing new.
    pull(&mut a, &server, 14).unwrap();
    let revocation = a.revoke(&b.fingerprint()).unwrap();
    assert_eq!(revocation.len(), 2, "removal, then the state re-written under the new epoch key");
    assert_eq!(revocation[1].epoch, 1);
    for block in &revocation {
        post(&mut server, block);
    }
    pull(&mut a, &server, 14).unwrap();
    post(&mut server, &a.write(&[set("account/x@y.fr", "password", b"pw2")]).unwrap());
    pull(&mut b, &server, 15).unwrap();
    assert!(!b.is_member());
    assert!(!b.chain().unwrap().can_read(1));
    assert_eq!(b.chain().unwrap().get("account/x@y.fr", "password"), Some(&b"pw1"[..]));
    assert!(b.write(&[set("a", "b", b"c")]).is_err());
    pull(&mut c, &server, 15).unwrap();
    assert_eq!(c.chain().unwrap().get("account/x@y.fr", "password"), Some(&b"pw2"[..]));
    assert_eq!(c.chain().unwrap().members().count(), 3);

    // A fresh restore after the revocation reads everything, and a later revocation still works.
    let mut d = Device::new().unwrap();
    let block = d.restore(&words, &server).unwrap();
    post(&mut server, &block);
    d.accept(server.clone(), 16).unwrap();
    assert_eq!(d.chain().unwrap().get("account/x@y.fr", "password"), Some(&b"pw2"[..]));
    pull(&mut c, &server, 16).unwrap();
    for block in c.revoke(&d.fingerprint()).unwrap() {
        post(&mut server, &block);
    }
    pull(&mut d, &server, 17).unwrap();
    assert!(!d.is_member() && !d.chain().unwrap().can_read(2));
}

#[test]
fn revoke_with_no_data_is_one_block() {
    let mut server = Vec::new();
    let mut a = Device::new().unwrap();
    post(&mut server, &a.create().unwrap().1);
    pull(&mut a, &server, 1).unwrap();
    let b = Device::new().unwrap();
    post(&mut server, &a.add_device(&b.fingerprint(), &b.bundle()).unwrap());
    pull(&mut a, &server, 2).unwrap();
    assert_eq!(a.revoke(&b.fingerprint()).unwrap().len(), 1);
    let recovery = *a.chain().unwrap().anchor();
    assert_eq!(a.revoke(&recovery).err(), Some(Error::Invalid("the recovery device cannot be removed")));
}

#[test]
fn tampered_or_reordered_block_rejected() {
    let mut server = Vec::new();
    let mut a = Device::new().unwrap();
    post(&mut server, &a.create().unwrap().1);
    pull(&mut a, &server, 1).unwrap();
    let first = a.write(&[set("o", "f", b"1")]).unwrap();
    post(&mut server, &first);
    pull(&mut a, &server, 1).unwrap();
    let second = a.write(&[set("o", "f", b"2")]).unwrap();
    let mut third_view = Device::load(&KEY, &a.save(&KEY).unwrap().0, &a.save(&KEY).unwrap().1).unwrap();
    third_view.accept(vec![second.clone()], 2).unwrap();
    let third = third_view.write(&[set("o", "f", b"3")]).unwrap();

    let mut tampered = second.clone();
    *tampered.payload.last_mut().unwrap() ^= 1;
    assert!(a.accept(vec![tampered], 3).is_err());
    assert!(a.accept(vec![third.clone(), second.clone()], 3).is_err(), "reordered");
    assert!(a.accept(vec![third.clone()], 3).is_err(), "gap");
    // Nothing changed on failure.
    assert_eq!((a.len(), a.verified_at()), (2, 1));
    a.accept(vec![second, third], 4).unwrap();
    assert_eq!(a.chain().unwrap().get("o", "f"), Some(&b"3"[..]));
}

#[test]
fn saved_state_round_trip_and_rollback_refused() {
    let mut server = Vec::new();
    let mut a = Device::new().unwrap();
    post(&mut server, &a.create().unwrap().1);
    pull(&mut a, &server, 5).unwrap();
    let (old_state, old_blocks) = a.save(&KEY).unwrap();
    post(&mut server, &a.write(&[set("o", "f", b"v")]).unwrap());
    pull(&mut a, &server, 6).unwrap();
    let (state, blocks) = a.save(&KEY).unwrap();

    let b = Device::load(&KEY, &state, &blocks).unwrap();
    assert_eq!(b.fingerprint(), a.fingerprint());
    assert_eq!((b.len(), b.verified_at()), (2, 6));
    assert_eq!(b.chain().unwrap().get("o", "f"), Some(&b"v"[..]));
    assert!(Device::load(&[8; 32], &state, &blocks).is_err(), "wrong vault key");
    assert!(Device::load(&KEY, &state, &old_blocks).is_err(), "block cache rolled back");
    assert!(Device::load(&KEY, &old_state, &old_blocks).is_ok());
    assert!(Device::load(&KEY, &state, &blocks[..blocks.len() - 1]).is_err(), "truncated");
}

#[test]
fn qr_and_ids() {
    let id = [0xab; 32];
    let qr = qr_text("00112233445566778899aabbccddeeff", &id);
    assert_eq!(parse_qr(&qr).unwrap(), ("00112233445566778899aabbccddeeff".into(), id));
    assert!(parse_qr("omb-sync:1:../x:00").is_err());
    assert!(parse_qr(&qr.replace("omb-sync:1:", "")).is_err());
    assert_eq!(parse_id(&hex(&id)).unwrap(), id);
    assert_eq!(chain_code(&id), "produce front turtle firm rival still push install produce front");
    assert_eq!(chain_code(&[0; 32]), ["abandon"; 10].join(" "));
    assert_eq!(chain_code(&[0xff; 32]), ["zoo"; 10].join(" "));
}
