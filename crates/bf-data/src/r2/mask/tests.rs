use super::*;

const K: &[u8] = b"0123456789abcdef0123456789abcdef";

#[test]
fn toggles_mask_the_right_segments() {
    let real = "Taxes/2026/return.pdf";
    assert_eq!(masked_key(real, false, false, K), real);
    let f = masked_key(real, true, false, K);
    let parts: Vec<&str> = f.split('/').collect();
    assert!(is_masked_segment(parts[0]) && is_masked_segment(parts[1]));
    assert_eq!(parts[2], "return.pdf");
    let n = masked_key(real, false, true, K);
    assert!(n.starts_with("Taxes/2026/") && is_masked_segment(&n["Taxes/2026/".len()..]));
    let both = masked_key(real, true, true, K);
    assert_eq!(both.split('/').count(), 3, "tree shape kept");
    assert!(both.split('/').all(is_masked_segment));
}

#[test]
fn deterministic_and_consistent_across_objects() {
    let a = masked_key("Taxes/2026/a.pdf", true, true, K);
    let b = masked_key("Taxes/2026/b.pdf", true, true, K);
    assert_eq!(a, masked_key("Taxes/2026/a.pdf", true, true, K));
    assert_eq!(a.rsplit_once('/').unwrap().0, b.rsplit_once('/').unwrap().0, "same folder, same prefix");
    assert_ne!(a, b);
    // The folder marker shares its files' prefix.
    assert_eq!(masked_key("Taxes/2026/", true, true, K), format!("{}/", a.rsplit_once('/').unwrap().0));
    // Another key gives other names.
    assert_ne!(a, masked_key("Taxes/2026/a.pdf", true, true, b"another key"));
    // A folder and a file with the same path don't collide.
    assert_ne!(masked_key("x/", true, true, K).trim_end_matches('/'), masked_key("x", true, true, K));
}

#[test]
fn recognises_masked_keys() {
    assert!(looks_masked(&masked_key("a/b.txt", false, true, K)));
    assert!(!looks_masked("Taxes/2026/return.pdf"));
    assert!(!is_masked_segment("abcdefghijklmnopqrstuvwxy1"), "digit outside base32");
    assert_eq!(base32(&[0u8; 16]).len(), SEGMENT_LEN);
}
