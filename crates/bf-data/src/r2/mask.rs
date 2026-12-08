//! Name masking at the client boundary. The app works with real keys
//! everywhere; [`KeyMask`] maps them to bucket keys on the way out and back
//! on the way in, so every service above the client is unaware of masking.
//!
//! A masked segment is a keyed HMAC of the real path (26 base32 chars), so the
//! same real path always lands on the same bucket key: overwrites, multipart
//! parts and resumed uploads need no allocation state. Folder segments are
//! masked when `folders` is on, the file name when `files` is on; the tree
//! shape is kept either way.

use futures::future::BoxFuture;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use bf_core::AppResult;

/// A masked segment's length: 128 bits of HMAC in base32.
pub const SEGMENT_LEN: usize = 26;

/// Where (and with what metadata) to write a real key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteTarget {
    pub remote: String,
    /// The sealed real path (`x-amz-meta-bfn`); `None` when unmasked.
    pub attr: Option<String>,
}

pub trait KeyMask: Send + Sync {
    /// Bucket key of the existing object at `real` (identity when unknown).
    fn remote(&self, real: &str) -> String;
    /// Bucket key a write of `real` goes to (no attribute: multipart parts).
    fn write_key(&self, real: &str) -> String;
    /// Bucket key and name attribute for writing `real`.
    fn for_write(&self, real: &str) -> AppResult<WriteTarget>;
    /// Real key of a listed bucket key; `None` = masked but not in the map.
    fn real(&self, remote: &str) -> Option<String>;
    /// Restore: open a masked object's name attribute and remember it.
    fn learn<'a>(&'a self, remote: &'a str, attr: Option<String>) -> BoxFuture<'a, Option<String>>;
    /// The object at `real` is gone.
    fn forget(&self, real: &str);
    /// A complete listing of the bucket: drop names of objects no longer there.
    fn retain(&self, present: &std::collections::HashSet<String>);
    /// Masking on, or any masked name known. When false, listing is a passthrough.
    fn active(&self) -> bool;
}

/// The masking key, derived from a file master key (own purpose label).
pub fn derive_mask_key(master: &[u8]) -> zeroize::Zeroizing<Vec<u8>> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(master).expect("hmac takes any key length");
    mac.update(b"byteflow.v1.mask-key");
    zeroize::Zeroizing::new(mac.finalize().into_bytes().to_vec())
}

/// One segment: HMAC-SHA256(key, tag ‖ path) truncated to 128 bits, base32.
fn segment(mask_key: &[u8], tag: u8, path: &str) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(mask_key).expect("hmac takes any key length");
    mac.update(&[tag]);
    mac.update(path.as_bytes());
    base32(&mac.finalize().into_bytes()[..16])
}

fn base32(bytes: &[u8]) -> String {
    const A: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let (mut out, mut acc, mut bits) = (String::with_capacity(SEGMENT_LEN), 0u32, 0u32);
    for &b in bytes {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(A[((acc >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(A[((acc << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// The bucket key for `real` with the given toggles. Folder markers (`a/b/`)
/// mask only folder segments.
pub fn masked_key(real: &str, folders: bool, files: bool, mask_key: &[u8]) -> String {
    let is_folder = real.ends_with('/');
    let trimmed = real.trim_end_matches('/');
    let parts: Vec<&str> = trimmed.split('/').collect();
    let mut out = String::with_capacity(real.len());
    let mut prefix = String::new();
    for (i, seg) in parts.iter().enumerate() {
        let leaf = i + 1 == parts.len() && !is_folder;
        prefix.push_str(seg);
        if !leaf {
            prefix.push('/');
        }
        let masked = if leaf { files } else { folders };
        if masked {
            out.push_str(&segment(mask_key, if leaf { b'f' } else { b'd' }, &prefix));
        } else {
            out.push_str(seg);
        }
        if !leaf {
            out.push('/');
        }
    }
    out
}

pub fn is_masked_segment(s: &str) -> bool {
    s.len() == SEGMENT_LEN && s.bytes().all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
}

/// Does any segment of this bucket key look masked?
pub fn looks_masked(remote: &str) -> bool {
    remote.trim_end_matches('/').split('/').any(is_masked_segment)
}

#[cfg(test)]
mod tests;
