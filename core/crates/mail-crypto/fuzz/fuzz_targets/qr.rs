#![no_main]
use libfuzzer_sys::fuzz_target;
use mail_crypto::sync;

fuzz_target!(|text: &str| {
    if let Ok((rendezvous, id)) = sync::parse_qr(text) {
        assert_eq!(sync::parse_qr(&sync::qr_text(&rendezvous, &id)).unwrap(), (rendezvous, id));
    }
    let _ = sync::parse_id(text);
});
