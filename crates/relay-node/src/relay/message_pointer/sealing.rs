//! Process-local HMAC-SHA256 sealing for kept messages and helper read tickets.

use sha2::{Digest, Sha256};

/// The key kept messages are sealed with: random per core process and never
/// written anywhere, so no other process can seal a file. A message kept
/// before the core restarted reads as a peer's. `None` when the system gave
/// no randomness: then nothing is sealed and every kept message reads as a
/// peer's, since any fixed key would let anyone compute a valid seal.
pub(super) fn seal_key() -> Option<&'static [u8; 32]> {
    static KEY: std::sync::OnceLock<Option<[u8; 32]>> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let mut key = [0u8; 32];
        match getrandom::getrandom(&mut key) {
            Ok(()) => Some(key),
            Err(error) => {
                crate::relay::diagnostics::write(format_args!(
                    "relay: no randomness for the kept-message seal ({error}); kept messages are not sealed and read as peer messages"
                ));
                None
            }
        }
    })
    .as_ref()
}

/// HMAC-SHA256 of `message` under `key` (RFC 2104).
pub(super) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|b| b ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

/// Process-local authentication for a helper read ticket. The domain must
/// be part of the serialized bytes; tickets never survive a Core restart.
pub(crate) fn authenticate(bytes: &[u8]) -> Option<String> {
    Some(
        hmac_sha256(seal_key()?, bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

pub(crate) fn authentic(bytes: &[u8], mac: &str) -> bool {
    authenticate(bytes).is_some_and(|expected| same_mac(&expected, mac))
}

pub(super) fn same_mac(expected: &str, actual: &str) -> bool {
    // Compared in full, without an early exit.
    expected.len() == actual.len()
        && expected
            .bytes()
            .zip(actual.bytes())
            .fold(0u8, |d, (a, b)| d | (a ^ b))
            == 0
}
