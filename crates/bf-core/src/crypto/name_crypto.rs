//! Masked-name attribute (name masking): the real path of an object whose
//! bucket key is masked, stored in its `x-amz-meta-bfn` metadata.
//!
//! ```text
//! "BFNAM1" saltLen(u8) salt memKib(u32BE) iters(u16BE) par(u8)
//!          wrapLen(u16BE) wrappedKey sealedName
//! wrappedKey = Envelope(nameKey, master, AAD "r2vault.v1.file.key")
//! sealedName = Envelope(u16BE(len) ‖ path ‖ zero padding, nameKey, AAD "byteflow.v1.name:<bucket key>")
//! ```
//!
//! The key part is laid out like the v2 file header, so a name opens with the
//! same key resolution as a file body (loaded epochs, external keys, the
//! passphrase): the passphrase alone recovers every name. The AAD binds a name
//! to its object, so names can't be swapped between objects; padding to a few
//! fixed sizes hides the name's length.

use base64::Engine;

use super::envelope::{AAD_FILE_KEY, Envelope};
use super::file_crypto::{Cursor, KdfInfo, ObjectKeyInfo, take_kdf, take_wrap};
use super::secure_bytes::random_secret;
use crate::failures::{AppFailure, AppResult};

pub const NAME_MAGIC: &[u8; 6] = b"BFNAM1";
/// The metadata header carrying the sealed name.
pub const NAME_META_HEADER: &str = "x-amz-meta-bfn";
/// Padded plaintext sizes (length prefix included). The largest keeps the
/// base64 header under R2's 8 KiB metadata limit.
const PAD_SIZES: [usize; 4] = [128, 512, 2048, 5632];
/// Longest real path that can be masked, in bytes.
pub const MAX_NAME_BYTES: usize = 5632 - 2;

fn name_aad(remote: &str) -> Vec<u8> {
    format!("byteflow.v1.name:{remote}").into_bytes()
}

/// Seal `path` for the object stored at `remote`; returns the header value.
pub fn seal_name(path: &str, remote: &str, master: &[u8], kdf: &KdfInfo) -> AppResult<String> {
    let bytes = path.as_bytes();
    if bytes.len() > MAX_NAME_BYTES {
        return Err(AppFailure::conflict("that path is too long to mask"));
    }
    let size = PAD_SIZES.into_iter().find(|s| bytes.len() + 2 <= *s).unwrap_or(PAD_SIZES[3]);
    let mut padded = vec![0u8; size];
    padded[..2].copy_from_slice(&(bytes.len() as u16).to_be_bytes());
    padded[2..2 + bytes.len()].copy_from_slice(bytes);

    let name_key = random_secret(32);
    let wrapped = Envelope::seal(&name_key, master, AAD_FILE_KEY)?;
    let sealed = Envelope::seal(&padded, &name_key, &name_aad(remote))?;

    let mut b = Vec::with_capacity(48 + wrapped.len() + sealed.len());
    b.extend_from_slice(NAME_MAGIC);
    b.push(kdf.salt.len() as u8);
    b.extend_from_slice(&kdf.salt);
    b.extend_from_slice(&kdf.params.memory_kib.to_be_bytes());
    b.extend_from_slice(&(kdf.params.iterations as u16).to_be_bytes());
    b.push(kdf.params.parallelism as u8);
    b.extend_from_slice(&(wrapped.len() as u16).to_be_bytes());
    b.extend_from_slice(&wrapped);
    b.extend_from_slice(&sealed);
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b))
}

/// A parsed attribute: the key part (for key resolution) and the sealed name.
pub struct SealedName {
    pub info: ObjectKeyInfo,
    sealed: Vec<u8>,
}

/// Parse an untrusted header value (bounds checked like the file header).
pub fn parse_name(attr: &str) -> AppResult<SealedName> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(attr.trim())
        .map_err(|_| AppFailure::crypto("corrupt name attribute"))?;
    let mut c = Cursor { b: &raw, at: 0 };
    if c.take(6)? != NAME_MAGIC {
        return Err(AppFailure::crypto("corrupt name attribute"));
    }
    let kdf = take_kdf(&mut c)?;
    let wrapped_key = take_wrap(&mut c)?;
    let sealed = raw[c.at..].to_vec();
    Ok(SealedName { info: ObjectKeyInfo { is_v2: true, wrapped_key, kdf: Some(kdf) }, sealed })
}

impl SealedName {
    /// Open with the master key that resolution found for `self.info`.
    pub fn open(&self, remote: &str, master: &[u8]) -> AppResult<String> {
        let name_key = Envelope::open(&self.info.wrapped_key, master, AAD_FILE_KEY)?;
        let padded = Envelope::open(&self.sealed, &name_key, &name_aad(remote))?;
        let len = padded.get(..2).map(|l| u16::from_be_bytes([l[0], l[1]]) as usize).unwrap_or(usize::MAX);
        let body = padded.get(2..2 + len).ok_or_else(|| AppFailure::crypto("corrupt name attribute"))?;
        String::from_utf8(body.to_vec()).map_err(|_| AppFailure::crypto("corrupt name attribute"))
    }
}

#[cfg(test)]
mod tests;
