#![no_main]
use libfuzzer_sys::fuzz_target;
use mail_crypto::sync;

fuzz_target!(|data: &[u8]| {
    if let Ok(blocks) = sync::decode_blocks(data) {
        assert_eq!(sync::encode_blocks(&blocks), data);
        // Replay against an arbitrary anchor: every block is checked, none may panic.
        if let Some(first) = blocks.first() {
            let _ = mail_crypto::chain::Chain::replay(&first.author, &blocks, None, None);
        }
    }
});
