use super::*;
use crate::crypto::kdf::{Argon2Params, PasswordHasher};
use crate::crypto::random_bytes;

fn kdf() -> KdfInfo {
    KdfInfo { salt: random_bytes(16), params: Argon2Params::test_weak() }
}

#[test]
fn round_trip_with_master_and_passphrase() {
    let k = kdf();
    let master = PasswordHasher::derive_key(b"correct horse", &k.salt, k.params).unwrap();
    let attr = seal_name("Taxes/2026/return.pdf", "abc/def", &master, &k).unwrap();
    let parsed = parse_name(&attr).unwrap();
    assert_eq!(parsed.open("abc/def", &master).unwrap(), "Taxes/2026/return.pdf");
    // The passphrase alone recovers it, through the same path as file bodies.
    let derived = crate::crypto::file_crypto::derive_key_for_info(&parsed.info, b"correct horse").unwrap();
    assert_eq!(parsed.open("abc/def", &derived).unwrap(), "Taxes/2026/return.pdf");
}

#[test]
fn bound_to_its_object_and_key() {
    let (k, master) = (kdf(), random_bytes(32));
    let parsed = parse_name(&seal_name("a.txt", "x1", &master, &k).unwrap()).unwrap();
    assert!(parsed.open("x2", &master).is_err(), "moved to another key");
    assert!(parsed.open("x1", &random_bytes(32)).is_err(), "wrong master");
}

#[test]
fn length_is_hidden_and_capped() {
    let (k, master) = (kdf(), random_bytes(32));
    let short = seal_name("a", "r", &master, &k).unwrap();
    let longer = seal_name(&"b".repeat(100), "r", &master, &k).unwrap();
    assert_eq!(short.len(), longer.len(), "same padding bucket");
    let max = seal_name(&"c".repeat(MAX_NAME_BYTES), "r", &master, &k).unwrap();
    assert!(max.len() + NAME_META_HEADER.len() < 8192, "fits R2's metadata limit");
    assert!(seal_name(&"c".repeat(MAX_NAME_BYTES + 1), "r", &master, &k).is_err());
}

#[test]
fn rejects_garbage() {
    assert!(parse_name("not base64 !!").is_err());
    assert!(parse_name("QkZFTkMy").is_err(), "wrong magic");
}
