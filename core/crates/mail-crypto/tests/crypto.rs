use base64::Engine as _;
use mail_crypto::*;

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

const P: Argon2Params = Argon2Params::INSECURE_TEST;

// ------------------------------------------------------------ KATs

/// draft-connolly-cfrg-xwing-kem test vectors (copied from the RustCrypto x-wing crate).
#[test]
fn xwing_kat() {
    let vectors: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("vectors/xwing.json")).unwrap();
    assert_eq!(vectors.len(), 3);
    for v in vectors {
        let field = |k: &str| hex(v[k].as_str().unwrap());
        let sk = KemSecretKey::from_seed(&field("sk").try_into().unwrap());
        assert_eq!(sk.public().to_bytes(), field("pk"));
        assert_eq!(sk.decapsulate(&field("ct")).unwrap().to_vec(), field("ss"));
    }
}

/// ML-DSA-65 keygen from seed 00..1f, vector from IETF LAMPS dilithium-certificates examples.
#[test]
fn ml_dsa_65_keygen_kat() {
    let pem = include_str!("vectors/ml-dsa-65.pub");
    let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap();
    let seed: [u8; 32] = core::array::from_fn(|i| i as u8);
    let sk = ml_dsa::SigningKey::<ml_dsa::MlDsa65>::from_seed(&seed.into());
    use ml_dsa::Keypair;
    assert_eq!(
        sk.verifying_key().encode().as_slice(),
        &der[der.len() - 1952..]
    );
}

/// RFC 8032 section 7.1, test 1.
#[test]
fn ed25519_kat() {
    use ed25519_dalek::Signer;
    let sk = ed25519_dalek::SigningKey::from_bytes(
        &hex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
            .try_into()
            .unwrap(),
    );
    assert_eq!(
        sk.verifying_key().as_bytes().to_vec(),
        hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
    );
    assert_eq!(
        sk.sign(b"").to_bytes().to_vec(),
        hex(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        )
    );
}

/// BIP39 reference vectors (trezor/python-mnemonic vectors.json, 256-bit entropy).
#[test]
fn bip39_kat() {
    let cases: [([u8; 32], &str); 3] = [
        (
            [0x00; 32],
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art",
        ),
        (
            [0x7f; 32],
            "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth title",
        ),
        (
            [0xff; 32],
            "zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo vote",
        ),
    ];
    for (seed, words) in cases {
        assert_eq!(seed_to_words(&seed).as_str(), words);
        assert_eq!(*words_to_seed(words).unwrap(), seed);
    }
}

/// draft-irtf-cfrg-xchacha-03 §A.3.1, https://www.ietf.org/archive/id/draft-irtf-cfrg-xchacha-03.txt
/// Raw AEAD, then our `open` (nonce || ciphertext || tag).
#[test]
fn xchacha20poly1305_kat() {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    let key: [u8; 32] = hex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f").try_into().unwrap();
    let iv = hex("404142434445464748494a4b4c4d4e4f5051525354555657");
    let aad = hex("50515253c0c1c2c3c4c5c6c7");
    let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
    let mut ct = hex(concat!(
        "bd6d179d3e83d43b9576579493c0e939572a1700252bfaccbed2902c21396cbb",
        "731c7f1b0b4aa6440bf3a82f4eda7e39ae64c6708c54c216cb96b72e1213b452",
        "2f8c9ba40db5d945b11b69b982c1bb9e3f3fac2bc369488f76b2383565d3fff9",
        "21f9664c97637da9768812f615c68b13b52e",
    ));
    ct.extend(hex("c0875924c1c7987947deafd8780acf49"));
    let aead = chacha20poly1305::XChaCha20Poly1305::new(&key.into());
    let nonce = chacha20poly1305::XNonce::try_from(&iv[..]).unwrap();
    assert_eq!(aead.encrypt(&nonce, Payload { msg: pt, aad: &aad }).unwrap(), ct);
    let sealed = [iv, ct].concat();
    assert_eq!(open(&key, &sealed, &aad).unwrap().as_slice(), pt);
}

/// RFC 9106 §5.3 (Argon2id, with secret and associated data), https://www.rfc-editor.org/rfc/rfc9106
/// Our `argon2id` takes neither, so it is checked against OpenSSL 3.5's independent Argon2id:
/// `openssl kdf -keylen 32 -kdfopt pass:password -kdfopt salt:somesaltsomesalt -kdfopt iter:3
/// -kdfopt memcost:64 -kdfopt lanes:1 ARGON2ID` (which also reproduces the RFC tag).
#[test]
fn argon2id_kat() {
    let params = argon2::ParamsBuilder::new()
        .m_cost(32)
        .t_cost(3)
        .p_cost(4)
        .output_len(32)
        .data(argon2::AssociatedData::new(&[4; 12]).unwrap())
        .build()
        .unwrap();
    let mut out = [0u8; 32];
    argon2::Argon2::new_with_secret(&[3; 8], argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .unwrap()
        .hash_password_into(&[1; 32], &[2; 16], &mut out)
        .unwrap();
    assert_eq!(out.to_vec(), hex("0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659"));

    let ours = argon2id(b"password", b"somesaltsomesalt", Argon2Params { m_kib: 64, t: 3, p: 1 }).unwrap();
    assert_eq!(ours.to_vec(), hex("6164c739a04e17de34a80bee65c6a58f4b8a240cbf5652f4a79e35ae02b7c616"));
}

/// Wycheproof hkdf_sha512_test.json tcId 1 and 73 (empty salt, as our `derive_key` uses),
/// https://github.com/C2SP/wycheproof/blob/main/testvectors_v1/hkdf_sha512_test.json
/// Our `derive_key` (info = "omb/v1/" || label) checked against OpenSSL 3.5's HKDF:
/// `openssl kdf -keylen 32 -kdfopt digest:SHA512 -kdfopt key:"input key material"
/// -kdfopt info:omb/v1/test/label HKDF`.
#[test]
fn hkdf_sha512_kat() {
    let cases = [
        ("24aeff2645e3e0f5494a9a102778c43a", "", "dd2599840b09699c6200b5cba79002b3aa75c61b"),
        (
            "ddba77f227f237c791c07ee7e1ce9d933ecad3614212cc98d4f12afc90a3b21f4c7c3b4c54f44ad7d1e8ce45cd36aad5cb0bbf84e90cb054a1e7dc558690c5fa",
            "6b478027231379b6bbed6c61732aad5636b5aab2",
            "1a4d9bb4aebb50780a57fe8e922dfbf5ba6018236b2196a0f96d704b063f739e",
        ),
    ];
    for (ikm, info, okm) in cases {
        let mut out = vec![0u8; okm.len() / 2];
        hkdf::Hkdf::<sha2::Sha512>::new(None, &hex(ikm)).expand(&hex(info), &mut out).unwrap();
        assert_eq!(out, hex(okm));
    }
    assert_eq!(
        derive_key(b"input key material", "test/label").to_vec(),
        hex("e80e533bbab8b56b871cea3aab6a2dbc702dc696be7687a93e276753f0984e70")
    );
}

/// BLAKE3 official vectors (first 32 bytes of each output),
/// https://github.com/BLAKE3-team/BLAKE3/blob/master/test_vectors/test_vectors.json
#[test]
fn blake3_kat() {
    const KEY: &[u8; 32] = b"whats the Elvish word for friend";
    const CONTEXT: &str = "BLAKE3 2019-12-27 16:29:52 test vectors context";
    let cases = [
        (0, "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262", "92b2b75604ed3c761f9d6f62392c8a9227ad0ea3f09573e783f1498a4ed60d26", "2cc39783c223154fea8dfb7c1b1660f2ac2dcbd1c1de8277b0b0dd39b7e50d7d"),
        (1, "2d3adedff11b61f14c886e35afa036736dcd87a74d27b5c1510225d0f592e213", "6d7878dfff2f485635d39013278ae14f1454b8c0a3a2d34bc1ab38228a80c95b", "b3e2e340a117a499c6cf2398a19ee0d29cca2bb7404c73063382693bf66cb06c"),
        (1023, "10108970eeda3eb932baac1428c7a2163b0e924c9a9e25b35bba72b28f70bd11", "c951ecdf03288d0fcc96ee3413563d8a6d3589547f2c2fb36d9786470f1b9d6e", "74a16c1c3d44368a86e1ca6df64be6a2f64cce8f09220787450722d85725dea5"),
        (1024, "42214739f095a406f3fc83deb889744ac00df831c10daa55189b5d121c855af7", "75c46f6f3d9eb4f55ecaaee480db732e6c2105546f1e675003687c31719c7ba4", "7356cd7720d5b66b6d0697eb3177d9f8d73a4a5c5e968896eb6a689684302706"),
        (1025, "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444", "357dc55de0c7e382c900fd6e320acc04146be01db6a8ce7210b7189bd664ea69", "effaa245f065fbf82ac186839a249707c3bddf6d3fdda22d1b95a3c970379bcb"),
    ];
    for (len, hash, keyed, derive) in cases {
        let input: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        assert_eq!(blake3::hash(&input).as_bytes().to_vec(), hex(hash), "hash {len}");
        assert_eq!(blake3::keyed_hash(KEY, &input).as_bytes().to_vec(), hex(keyed), "keyed {len}");
        assert_eq!(blake3::derive_key(CONTEXT, &input).to_vec(), hex(derive), "derive_key {len}");
    }
}

/// NIST ACVP ML-DSA-65 sigGen (deterministic) and sigVer, external interface, pure (the mode our
/// hybrid signature uses, `verify_with_context`). Source URL in the vector file.
#[test]
fn ml_dsa_65_acvp_kat() {
    use ml_dsa::{EncodedSignature, EncodedVerifyingKey, ExpandedSigningKey, MlDsa65, Signature, VerifyingKey};
    let file: serde_json::Value = serde_json::from_str(include_str!("vectors/ml-dsa-65-acvp.json")).unwrap();
    let field = |v: &serde_json::Value, k: &str| hex(v[k].as_str().unwrap());
    let vk = |v: &serde_json::Value| {
        VerifyingKey::<MlDsa65>::decode(&EncodedVerifyingKey::<MlDsa65>::try_from(&field(v, "pk")[..]).unwrap())
    };
    for v in file["sigGen"].as_array().unwrap() {
        let sk = ml_dsa::ExpandedSigningKeyBytes::<MlDsa65>::try_from(&field(v, "sk")[..]).unwrap();
        #[allow(deprecated)]
        let sk = ExpandedSigningKey::<MlDsa65>::from_expanded(&sk);
        let sig = sk.sign_deterministic(&field(v, "message"), &field(v, "context")).unwrap();
        assert_eq!(sig.encode().to_vec(), field(v, "signature"), "sigGen {}", v["tcId"]);
        assert!(vk(v).verify_with_context(&field(v, "message"), &field(v, "context"), &sig));
    }
    let ver = file["sigVer"].as_array().unwrap();
    assert!(ver.iter().any(|v| v["testPassed"] == true) && ver.iter().any(|v| v["testPassed"] == false));
    for v in ver {
        let ok = EncodedSignature::<MlDsa65>::try_from(&field(v, "signature")[..])
            .ok()
            .and_then(|enc| Signature::<MlDsa65>::decode(&enc))
            .is_some_and(|sig| vk(v).verify_with_context(&field(v, "message"), &field(v, "context"), &sig));
        assert_eq!(ok, v["testPassed"] == true, "sigVer {}: {}", v["tcId"], v["reason"]);
    }
}

// ------------------------------------------------------------ Round trips and rejections

#[test]
fn kem_round_trip() {
    let sk = KemSecretKey::generate().unwrap();
    let pk = KemPublicKey::from_bytes(&sk.public().to_bytes()).unwrap();
    let (ct, ss) = pk.encapsulate();
    assert_eq!(ct.len(), KEM_CIPHERTEXT_LEN);
    assert_eq!(*sk.decapsulate(&ct).unwrap(), *ss);
    // Another key gets a different (implicitly rejected) secret.
    assert_ne!(
        *KemSecretKey::generate().unwrap().decapsulate(&ct).unwrap(),
        *ss
    );
    assert!(sk.decapsulate(&ct[1..]).is_err());
}

#[test]
fn hybrid_signature() {
    let sk = SigningKey::generate().unwrap();
    let vk = VerifyingKey::from_bytes(&sk.verifying_key().to_bytes()).unwrap();
    let sig = sk.sign(b"chain-block", b"hello").unwrap();
    assert_eq!(sig.len(), SIGNATURE_LEN);
    vk.verify(b"chain-block", b"hello", &sig).unwrap();

    assert_eq!(
        vk.verify(b"other-context", b"hello", &sig),
        Err(Error::BadSignature)
    );
    assert_eq!(
        vk.verify(b"chain-block", b"hellO", &sig),
        Err(Error::BadSignature)
    );
    // Breaking either half alone must fail.
    for i in [0, 64, SIGNATURE_LEN - 1] {
        let mut bad = sig.clone();
        bad[i] ^= 1;
        assert_eq!(
            vk.verify(b"chain-block", b"hello", &bad),
            Err(Error::BadSignature),
            "byte {i}"
        );
    }
    // Ed25519 half from another key with a valid ML-DSA half: rejected.
    let other = SigningKey::generate()
        .unwrap()
        .sign(b"chain-block", b"hello")
        .unwrap();
    let mut mixed = other[..64].to_vec();
    mixed.extend_from_slice(&sig[64..]);
    assert_eq!(
        vk.verify(b"chain-block", b"hello", &mixed),
        Err(Error::BadSignature)
    );
    assert!(sk.sign(&[0; 256], b"x").is_err());
}

#[test]
fn aead() {
    let k = random_key().unwrap();
    let sealed = seal(&k, b"secret", b"aad").unwrap();
    assert_eq!(sealed.len(), 24 + 6 + 16);
    assert_eq!(open(&k, &sealed, b"aad").unwrap().as_slice(), b"secret");
    assert_ne!(
        seal(&k, b"secret", b"aad").unwrap()[..24],
        sealed[..24],
        "nonce must be random"
    );

    assert_eq!(
        open(&random_key().unwrap(), &sealed, b"aad"),
        Err(Error::Decrypt)
    );
    assert_eq!(open(&k, &sealed, b"AAD"), Err(Error::Decrypt));
    let mut bad = sealed.clone();
    *bad.last_mut().unwrap() ^= 1;
    assert_eq!(open(&k, &bad, b"aad"), Err(Error::Decrypt));
    bad = sealed.clone();
    bad[0] ^= 1;
    assert_eq!(open(&k, &bad, b"aad"), Err(Error::Decrypt));
    assert_eq!(open(&k, &sealed[..10], b"aad"), Err(Error::Decrypt));
}

#[test]
fn kdfs() {
    let a = derive_key(b"ikm", "test/a");
    assert_eq!(*a, *derive_key(b"ikm", "test/a"));
    assert_ne!(*a, *derive_key(b"ikm", "test/b"));
    let salt = [7u8; 16];
    let x = argon2id(b"pw", &salt, P).unwrap();
    assert_eq!(*x, *argon2id(b"pw", &salt, P).unwrap());
    assert_ne!(*x, *argon2id(b"pw", &[8u8; 16], P).unwrap());
    assert_eq!(
        Argon2Params::DEFAULT,
        Argon2Params {
            m_kib: 262144,
            t: 3,
            p: 1
        }
    );
}

#[test]
fn recovery_phrase_and_device() {
    let seed = random_key().unwrap();
    let words = seed_to_words(&seed);
    assert_eq!(words.split(' ').count(), 24);
    assert_eq!(
        *words_to_seed(&format!("  {}\n", words.to_uppercase())).unwrap(),
        *seed
    );

    // Bad checksum: swap the last word.
    let mut w: Vec<&str> = words.split(' ').collect();
    w[23] = if w[23] == "abandon" {
        "ability"
    } else {
        "abandon"
    };
    assert!(words_to_seed(&w.join(" ")).is_err());
    assert!(words_to_seed("abandon abandon").is_err());
    assert!(words_to_seed("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about").is_err(), "12 words refused");

    // The recovery device is fully determined by the seed.
    let a = DeviceKeys::recovery(&seed);
    let b = DeviceKeys::recovery(&words_to_seed(&words).unwrap());
    assert_eq!(a.kem.public().to_bytes(), b.kem.public().to_bytes());
    assert!(a.sig.verifying_key() == b.sig.verifying_key());
    assert_eq!(a.seed(), b.seed());
    let c = DeviceKeys::recovery(&random_key().unwrap());
    assert_ne!(a.kem.public().to_bytes(), c.kem.public().to_bytes());
    // Signatures from the recovery device verify across the re-derivation.
    let sig = a.sig.sign(b"ctx", b"m").unwrap();
    b.sig.verifying_key().verify(b"ctx", b"m", &sig).unwrap();
}

// ------------------------------------------------------------ Vault

#[test]
fn vault_slots() {
    let mut v = Vault::create(&Unlock::Passphrase("correct horse"), P).unwrap();
    let dek = *v.dek();
    let pass_id = v.header().slots[0].id;

    let ks = random_key().unwrap();
    let hw = random_key().unwrap();
    let rec = random_key().unwrap();
    let ks_id = v.add_slot(&Unlock::Keystore(&ks), P).unwrap();
    let pin_id = v
        .add_slot(
            &Unlock::Pin {
                pin: "123456",
                hw_secret: &hw,
            },
            P,
        )
        .unwrap();
    v.add_slot(&Unlock::Recovery(&rec), P).unwrap();

    let header = VaultHeader::from_json(&v.header().to_json()).unwrap();
    assert_eq!(&header, v.header());

    let open = |how: &Unlock| Vault::unlock(header.clone(), how).map(|v| *v.dek());
    assert_eq!(open(&Unlock::Passphrase("correct horse")).unwrap(), dek);
    assert_eq!(open(&Unlock::Keystore(&ks)).unwrap(), dek);
    assert_eq!(
        open(&Unlock::Pin {
            pin: "123456",
            hw_secret: &hw
        })
        .unwrap(),
        dek
    );
    assert_eq!(open(&Unlock::Recovery(&rec)).unwrap(), dek);

    assert_eq!(open(&Unlock::Passphrase("wrong")), Err(Error::Decrypt));
    assert_eq!(open(&Unlock::Keystore(&hw)), Err(Error::Decrypt));
    assert_eq!(
        open(&Unlock::Pin {
            pin: "123457",
            hw_secret: &hw
        }),
        Err(Error::Decrypt)
    );
    assert_eq!(
        open(&Unlock::Pin {
            pin: "123456",
            hw_secret: &ks
        }),
        Err(Error::Decrypt),
        "PIN alone is not enough"
    );

    // Change passphrase: DEK unchanged, old passphrase refused.
    v.change_passphrase(pass_id, "new passphrase", P).unwrap();
    let h = v.header().clone();
    assert_eq!(
        *Vault::unlock(h.clone(), &Unlock::Passphrase("new passphrase"))
            .unwrap()
            .dek(),
        dek
    );
    assert!(Vault::unlock(h.clone(), &Unlock::Passphrase("correct horse")).is_err());
    assert_eq!(h.wrapped_dek, header.wrapped_dek);
    assert!(v.change_passphrase(ks_id, "x", P).is_err());

    // Remove slots; the last one cannot be removed.
    v.remove_slot(pin_id).unwrap();
    assert!(
        Vault::unlock(
            v.header().clone(),
            &Unlock::Pin {
                pin: "123456",
                hw_secret: &hw
            }
        )
        .is_err()
    );
    assert!(v.remove_slot(pin_id).is_err());
    let ids: Vec<u32> = v.header().slots.iter().map(|s| s.id).collect();
    for id in &ids[1..] {
        v.remove_slot(*id).unwrap();
    }
    assert!(v.remove_slot(ids[0]).is_err());
    // New slot ids never reuse a live id.
    let new_id = v.add_slot(&Unlock::Keystore(&ks), P).unwrap();
    assert!(!ids[..1].contains(&new_id));
}

#[test]
fn vault_tamper() {
    let ks = random_key().unwrap();
    let v = Vault::create(&Unlock::Keystore(&ks), P).unwrap();
    let mut h = v.header().clone();
    h.wrapped_dek[30] ^= 1;
    assert!(Vault::unlock(h, &Unlock::Keystore(&ks)).is_err());

    // Moving a wrapped VK to another slot id breaks the AAD.
    let mut h = v.header().clone();
    h.slots[0].id = 9;
    assert!(Vault::unlock(h, &Unlock::Keystore(&ks)).is_err());

    let mut h = v.header().clone();
    h.version = 2;
    assert!(VaultHeader::from_json(&h.to_json()).is_err());
    assert!(Vault::unlock(h, &Unlock::Keystore(&ks)).is_err());
}

#[test]
fn vault_prf_slots() {
    let mut v = Vault::create(&Unlock::Passphrase("correct horse"), P).unwrap();
    let dek = *v.dek();
    let (prf_a, prf_b) = (random_key().unwrap(), random_key().unwrap());
    let salt = *random_key().unwrap();
    // A passkey is never the first (only) method.
    assert!(Vault::create(&Unlock::Prf { credential_id: b"a", output: &prf_a }, P).is_err());
    let a = v.add_prf_slot(b"cred-a", salt, "Phone", &prf_a).unwrap();
    v.add_prf_slot(b"cred-b", salt, "Key", &prf_b).unwrap();
    assert!(v.add_prf_slot(b"cred-a", salt, "again", &prf_a).is_err(), "duplicate credential");

    let header = VaultHeader::from_json(&v.header().to_json()).unwrap();
    let ids: Vec<&[u8]> = header.prf_slots().map(|(_, id, _)| id).collect();
    assert_eq!(ids, [b"cred-a".as_slice(), b"cred-b"]);
    let open = |id: &[u8], output: &[u8; 32]| {
        Vault::unlock(header.clone(), &Unlock::Prf { credential_id: id, output }).map(|v| *v.dek())
    };
    assert_eq!(open(b"cred-a", &prf_a).unwrap(), dek);
    assert_eq!(open(b"cred-b", &prf_b).unwrap(), dek);
    // Wrong PRF output, or another passkey's output: Decrypt.
    assert_eq!(open(b"cred-a", &prf_b), Err(Error::Decrypt));
    assert_eq!(open(b"cred-a", &random_key().unwrap()), Err(Error::Decrypt));
    assert_eq!(open(b"unknown", &prf_a), Err(Error::Decrypt));
    // The passphrase still opens it.
    assert_eq!(*Vault::unlock(header.clone(), &Unlock::Passphrase("correct horse")).unwrap().dek(), dek);

    // The passphrase slot cannot go while only passkeys would remain.
    let pass_id = v.header().slots[0].id;
    assert!(v.remove_slot(pass_id).is_err());
    // Removing a passkey needs no secret and keeps the others.
    let mut h = header.clone();
    h.remove_prf_slot(b"cred-a").unwrap();
    assert!(h.remove_prf_slot(b"cred-a").is_err());
    assert!(Vault::unlock(h.clone(), &Unlock::Prf { credential_id: b"cred-a", output: &prf_a }).is_err());
    assert_eq!(*Vault::unlock(h, &Unlock::Prf { credential_id: b"cred-b", output: &prf_b }).unwrap().dek(), dek);
    v.remove_slot(a).unwrap();
}

#[test]
fn random_tokens() {
    let t = random_token();
    assert_eq!(t.len(), 64);
    assert!(t.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    assert_ne!(t, random_token());
}
