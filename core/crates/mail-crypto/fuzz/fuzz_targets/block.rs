#![no_main]
use libfuzzer_sys::fuzz_target;
use mail_crypto::chain::{Block, DeviceBundle};

fuzz_target!(|data: &[u8]| {
    // Canonical encoding: whatever parses re-encodes to the same bytes.
    if let Ok(block) = Block::from_bytes(data) {
        assert_eq!(block.to_bytes(), data);
    }
    let _ = DeviceBundle::from_bytes(data);
});
