// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

// Unless required by applicable law or agreed to in writing,
// this software is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR REPRESENTATIONS OF ANY KIND, either express or
// implied. See the LICENSE-MIT and LICENSE-APACHE files for the
// specific language governing permissions and limitations under
// each license.

//! The standard security handler (ISO 32000-2, 7.6.4): opening a document that
//! needs no password, decrypting its strings and streams, and encrypting what a
//! revision appends.
//!
//! Many encrypted PDFs have an empty user password: they open in any viewer, and
//! the encryption only states permissions. Those are read here; a document that
//! asks for a password is [`Error::UnsupportedFeature`]. Permissions are not
//! enforced: an appended revision keeps the document's encryption as it is.

use aes::{
    cipher::{consts::U16, BlockCipherDecrypt, BlockCipherEncrypt, BlockSizeUser, KeyInit},
    Aes128, Aes256,
};
use sha2::{Digest, Sha256, Sha384, Sha512};

use super::lexer::{invalid, Dictionary, Reference, Value, MAX_DEPTH};
use crate::{Error, Result};

/// The padding a password is extended with (Algorithm 2, step a).
const PAD: [u8; 32] = [
    0x28, 0xbf, 0x4e, 0x5e, 0x4e, 0x75, 0x8a, 0x41, 0x64, 0x00, 0x4e, 0x56, 0xff, 0xfa, 0x01, 0x08,
    0x2e, 0x2e, 0x00, 0xb6, 0xd0, 0x68, 0x3e, 0x80, 0x2f, 0x0c, 0xa9, 0xfe, 0x64, 0x53, 0x69, 0x7a,
];

/// How a crypt filter encrypts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Method {
    /// Not encrypted.
    Identity,
    Rc4,
    /// AES-128 in CBC mode.
    AesV2,
    /// AES-256 in CBC mode.
    AesV3,
}

impl Method {
    /// The crypt filter method name, which labels an encrypted item's transfer
    /// encoding.
    pub(super) fn label(self) -> &'static str {
        match self {
            Method::Identity => "Identity",
            Method::Rc4 => "RC4",
            Method::AesV2 => "AESV2",
            Method::AesV3 => "AESV3",
        }
    }
}

/// What a stream holds, which decides its crypt filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Content {
    /// An XMP metadata stream (`/Type /Metadata`).
    Metadata,
    /// An embedded file stream, such as a C2PA store.
    EmbeddedFile,
    /// Any other stream, such as an object stream.
    Other,
}

/// A document's encryption: its file key and the methods its crypt filters use.
#[derive(Clone, Debug)]
pub(super) struct Security {
    key: Vec<u8>,
    strings: Method,
    streams: Method,
    files: Method,
    encrypt_metadata: bool,
    /// Whether the document has crypt filters (version 4 and later), so a stream
    /// can be left unencrypted with an Identity crypt filter.
    crypt_filters: bool,
}

/// The key and method for one object's strings or one stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Cipher {
    method: Method,
    key: Vec<u8>,
    reference: Reference,
}

fn unsupported(reason: &'static str) -> Error {
    Error::UnsupportedFeature(reason)
}

/// A non-negative integer entry, or `default` if absent.
fn number(dict: &Dictionary, key: &[u8], default: u64) -> Result<u64> {
    match dict.get(key) {
        None => Ok(default),
        Some(value) => value.clone().integer(),
    }
}

/// The permissions entry: a 32-bit value some writers give as a negative number
/// and others as its unsigned equivalent.
fn permissions(dict: &Dictionary) -> Result<[u8; 4]> {
    let text = match dict.get(b"P".as_slice()) {
        Some(Value::Integer(n)) => n.to_string(),
        Some(Value::Scalar(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        _ => return Err(invalid("missing or invalid encryption P")),
    };
    let value: i64 = text.parse().map_err(|_| invalid("invalid encryption P"))?;
    let value = i32::try_from(value)
        .or_else(|_| u32::try_from(value).map(|v| v as i32))
        .map_err(|_| invalid("encryption P out of range"))?;
    Ok(value.to_le_bytes())
}

fn bytes<'a>(dict: &'a Dictionary, key: &[u8], len: usize) -> Result<&'a [u8]> {
    match dict.get(key) {
        Some(Value::Bytes(bytes)) if bytes.len() >= len => Ok(&bytes[..len]),
        _ => Err(invalid("missing or short encryption string")),
    }
}

impl Security {
    /// Open a document's encryption dictionary with an empty password, as the
    /// user and then as the owner. `id` is the first element of the trailer's `ID`.
    pub(super) fn open(dict: &Dictionary, id: &[u8]) -> Result<Self> {
        if !dict
            .get(b"Filter".as_slice())
            .is_some_and(|v| v.is_name(b"Standard"))
        {
            return Err(unsupported(
                "PDF security handlers other than the standard one",
            ));
        }
        let version = number(dict, b"V", 0)?;
        let revision = number(dict, b"R", 0)?;
        let (strings, streams, files) = match version {
            1 | 2 => (Method::Rc4, Method::Rc4, Method::Rc4),
            4 | 5 => {
                let strings = crypt_filter(dict, b"StrF")?;
                let streams = crypt_filter(dict, b"StmF")?;
                let files = match dict.get(b"EFF".as_slice()) {
                    Some(_) => crypt_filter(dict, b"EFF")?,
                    None => streams,
                };
                (strings, streams, files)
            }
            _ => {
                return Err(unsupported(
                    "PDF encryption versions other than 1, 2, 4 and 5",
                ))
            }
        };
        let methods = [strings, streams, files];
        let aes256 = version == 5;
        if aes256 != methods.contains(&Method::AesV3)
            && methods.iter().any(|m| *m != Method::Identity)
        {
            return Err(invalid("AESV3 crypt filters require encryption version 5"));
        }
        let encrypt_metadata = !matches!(
            dict.get(b"EncryptMetadata".as_slice()),
            Some(Value::Scalar(value)) if value == b"false"
        );
        let key = if aes256 {
            if !matches!(revision, 5 | 6) {
                return Err(unsupported(
                    "AES-256 PDF security handler revisions other than 5 and 6",
                ));
            }
            key_aes256(dict, revision == 6)?
        } else {
            if !matches!(revision, 2..=4) {
                return Err(unsupported(
                    "PDF security handler revisions other than 2 to 6",
                ));
            }
            let bits = if version == 1 {
                40
            } else {
                number(dict, b"Length", if version == 4 { 128 } else { 40 })?
            };
            if !(40..=128).contains(&bits) || bits % 8 != 0 {
                return Err(invalid("invalid encryption key length"));
            }
            let mut len = (bits / 8) as usize;
            if methods.contains(&Method::AesV2) {
                len = 16;
            }
            let p = permissions(dict)?;
            let rc4 = Rc4Handler {
                o: bytes(dict, b"O", 32)?,
                u: bytes(dict, b"U", 32)?,
                p,
                id,
                revision,
                len,
                encrypt_metadata,
            };
            rc4.key()?
        };
        Ok(Self {
            key,
            strings,
            streams,
            files,
            encrypt_metadata,
            crypt_filters: version >= 4,
        })
    }

    /// Whether a stream can be left unencrypted with an Identity crypt filter.
    pub(super) fn crypt_filters(&self) -> bool {
        self.crypt_filters
    }

    /// The method a stream of `content` is encrypted with, when it names no crypt
    /// filter of its own.
    fn stream_method(&self, content: Content) -> Method {
        match content {
            Content::Metadata if !self.encrypt_metadata => Method::Identity,
            Content::EmbeddedFile => self.files,
            Content::Metadata | Content::Other => self.streams,
        }
    }

    /// The cipher for the strings of `reference`.
    pub(super) fn strings(&self, reference: Reference) -> Cipher {
        self.cipher(self.strings, reference)
    }

    /// The cipher for a stream of `content` in object `reference`, or `None` if it
    /// is not encrypted.
    pub(super) fn stream(&self, content: Content, reference: Reference) -> Option<Cipher> {
        let method = self.stream_method(content);
        (method != Method::Identity).then(|| self.cipher(method, reference))
    }

    /// The key for `method` in object `reference` (Algorithm 1; AES-256 uses the
    /// file key as it is).
    fn cipher(&self, method: Method, reference: Reference) -> Cipher {
        let key = match method {
            Method::Identity | Method::AesV3 => self.key.clone(),
            Method::Rc4 | Method::AesV2 => {
                let mut ctx = md5::Context::new();
                ctx.consume(&self.key);
                ctx.consume(&reference.0.to_le_bytes()[..3]);
                ctx.consume(reference.1.to_le_bytes());
                if method == Method::AesV2 {
                    ctx.consume(b"sAlT");
                }
                let digest = ctx.compute().0;
                digest[..(self.key.len() + 5).min(16)].to_vec()
            }
        };
        Cipher {
            method,
            key,
            reference,
        }
    }
}

/// The method of the crypt filter `entry` names (`StrF`, `StmF` or `EFF`).
fn crypt_filter(dict: &Dictionary, entry: &[u8]) -> Result<Method> {
    let name = match dict.get(entry) {
        None => return Ok(Method::Identity),
        Some(Value::Name(name)) => name,
        Some(_) => return Err(invalid("crypt filter name must be a name")),
    };
    if name == b"Identity" {
        return Ok(Method::Identity);
    }
    let Some(Value::Dictionary(filters)) = dict.get(b"CF".as_slice()) else {
        return Err(invalid("missing crypt filter dictionary"));
    };
    let Some(Value::Dictionary(filter)) = filters.get(name.as_slice()) else {
        return Err(invalid("undefined crypt filter"));
    };
    match filter.get(b"CFM".as_slice()) {
        None => Ok(Method::Identity),
        Some(value) if value.is_name(b"None") => Ok(Method::Identity),
        Some(value) if value.is_name(b"V2") => Ok(Method::Rc4),
        Some(value) if value.is_name(b"AESV2") => Ok(Method::AesV2),
        Some(value) if value.is_name(b"AESV3") => Ok(Method::AesV3),
        Some(_) => Err(unsupported(
            "PDF crypt filter methods other than V2, AESV2 and AESV3",
        )),
    }
}

/// The inputs of the RC4 and AES-128 handlers (revisions 2 to 4).
struct Rc4Handler<'a> {
    o: &'a [u8],
    u: &'a [u8],
    p: [u8; 4],
    id: &'a [u8],
    revision: u64,
    len: usize,
    encrypt_metadata: bool,
}

impl Rc4Handler<'_> {
    /// The file key for an empty user password, or for an empty owner password.
    fn key(&self) -> Result<Vec<u8>> {
        let user = self.file_key(&PAD);
        if self.user_matches(&user) {
            return Ok(user);
        }
        let user = self.file_key(&self.user_password_from_owner(&PAD));
        if self.user_matches(&user) {
            return Ok(user);
        }
        Err(unsupported("password-protected PDF"))
    }

    /// Algorithm 2: the file key for a padded user password.
    fn file_key(&self, padded: &[u8; 32]) -> Vec<u8> {
        let mut ctx = md5::Context::new();
        ctx.consume(padded);
        ctx.consume(self.o);
        ctx.consume(self.p);
        ctx.consume(self.id);
        if self.revision >= 4 && !self.encrypt_metadata {
            ctx.consume([0xff; 4]);
        }
        let mut hash = ctx.compute().0;
        if self.revision >= 3 {
            for _ in 0..50 {
                hash = md5::compute(&hash[..self.len]).0;
            }
        }
        hash[..self.len].to_vec()
    }

    /// Algorithms 4 and 5: whether `key` is the one the `U` entry was made with.
    fn user_matches(&self, key: &[u8]) -> bool {
        if self.revision == 2 {
            return rc4(key, &PAD) == self.u;
        }
        let mut ctx = md5::Context::new();
        ctx.consume(PAD);
        ctx.consume(self.id);
        let mut value = ctx.compute().0.to_vec();
        for i in 0..20u8 {
            let round: Vec<u8> = key.iter().map(|b| b ^ i).collect();
            value = rc4(&round, &value);
        }
        value[..16] == self.u[..16]
    }

    /// Algorithm 7: the padded user password an owner password unlocks.
    fn user_password_from_owner(&self, owner: &[u8; 32]) -> [u8; 32] {
        let mut hash = md5::compute(owner).0;
        if self.revision >= 3 {
            for _ in 0..50 {
                hash = md5::compute(hash).0;
            }
        }
        let key = &hash[..self.len];
        let mut user = self.o.to_vec();
        if self.revision == 2 {
            user = rc4(key, &user);
        } else {
            for i in (0..20u8).rev() {
                let round: Vec<u8> = key.iter().map(|b| b ^ i).collect();
                user = rc4(&round, &user);
            }
        }
        let mut padded = [0; 32];
        padded.copy_from_slice(&user[..32]);
        padded
    }
}

/// The AES-256 file key (Algorithm 2.A) for an empty user password, or for an
/// empty owner password. Revision 6 uses the iterated hash of Algorithm 2.B;
/// revision 5 (deprecated) a single SHA-256.
fn key_aes256(dict: &Dictionary, revision6: bool) -> Result<Vec<u8>> {
    let o = bytes(dict, b"O", 48)?;
    let u = bytes(dict, b"U", 48)?;
    let hash = |salt: &[u8], extra: &[u8]| hash_aes256(b"", salt, extra, revision6);
    let (intermediate, wrapped) = if hash(&u[32..40], &[]) == u[..32] {
        (hash(&u[40..48], &[]), bytes(dict, b"UE", 32)?)
    } else if hash(&o[32..40], u) == o[..32] {
        (hash(&o[40..48], u), bytes(dict, b"OE", 32)?)
    } else {
        return Err(unsupported("password-protected PDF"));
    };
    let mut key = wrapped.to_vec();
    cbc_decrypt_no_padding::<Aes256>(&intermediate, &[0; 16], &mut key)?;
    Ok(key)
}

/// The password hash of Algorithms 2.A and 2.B.
fn hash_aes256(password: &[u8], salt: &[u8], extra: &[u8], revision6: bool) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(password);
    hasher.update(salt);
    hasher.update(extra);
    let mut k: Vec<u8> = hasher.finalize().to_vec();
    if !revision6 {
        let mut out = [0; 32];
        out.copy_from_slice(&k[..32]);
        return out;
    }
    let mut round = 0u32;
    loop {
        let mut block = Vec::with_capacity(64 * (password.len() + k.len() + extra.len()));
        for _ in 0..64 {
            block.extend_from_slice(password);
            block.extend_from_slice(&k);
            block.extend_from_slice(extra);
        }
        let mut iv = [0; 16];
        iv.copy_from_slice(&k[16..32]);
        // A multiple of 16 bytes, since 64 is.
        let mut chain = iv;
        let cipher = Aes128::new_from_slice(&k[..16]).expect("16-byte key");
        for chunk in block.as_chunks_mut::<16>().0 {
            for (byte, previous) in chunk.iter_mut().zip(chain) {
                *byte ^= previous;
            }
            let mut b = aes::Block::default();
            b.copy_from_slice(chunk);
            cipher.encrypt_block(&mut b);
            chunk.copy_from_slice(&b);
            chain.copy_from_slice(&b);
        }
        let e = block;
        let modulus = e[..16].iter().map(|&b| u32::from(b)).sum::<u32>() % 3;
        k = match modulus {
            0 => Sha256::digest(&e).to_vec(),
            1 => Sha384::digest(&e).to_vec(),
            _ => Sha512::digest(&e).to_vec(),
        };
        round += 1;
        let last = u32::from(*e.last().unwrap_or(&0));
        if round >= 64 && last <= round - 32 {
            break;
        }
    }
    let mut out = [0; 32];
    out.copy_from_slice(&k[..32]);
    out
}

/// RC4 with `key` over `data`. An empty key, which no derivation produces,
/// leaves the data as it is rather than dividing by zero.
fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    if key.is_empty() {
        return data.to_vec();
    }
    let mut s: [u8; 256] = std::array::from_fn(|i| i as u8);
    let mut j = 0u8;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, j as usize);
    }
    let (mut i, mut j) = (0u8, 0u8);
    data.iter()
        .map(|&byte| {
            i = i.wrapping_add(1);
            j = j.wrapping_add(s[i as usize]);
            s.swap(i as usize, j as usize);
            byte ^ s[s[i as usize].wrapping_add(s[j as usize]) as usize]
        })
        .collect()
}

fn cbc_decrypt_no_padding<C: BlockCipherDecrypt + BlockSizeUser<BlockSize = U16> + KeyInit>(
    key: &[u8],
    iv: &[u8],
    data: &mut [u8],
) -> Result<()> {
    if !data.len().is_multiple_of(16) {
        return Err(invalid("AES data is not a whole number of blocks"));
    }
    let cipher = C::new_from_slice(key).map_err(|_| invalid("invalid AES key length"))?;
    let mut chain = [0u8; 16];
    chain.copy_from_slice(iv);
    for chunk in data.as_chunks_mut::<16>().0 {
        let mut block = aes::Block::default();
        block.copy_from_slice(chunk);
        let next = block;
        cipher.decrypt_block(&mut block);
        for (out, (plain, previous)) in chunk.iter_mut().zip(block.iter().zip(chain)) {
            *out = plain ^ previous;
        }
        chain.copy_from_slice(&next);
    }
    Ok(())
}

fn cbc_encrypt<C: BlockCipherEncrypt + BlockSizeUser<BlockSize = U16> + KeyInit>(
    key: &[u8],
    iv: &[u8; 16],
    data: &[u8],
) -> Vec<u8> {
    let cipher = C::new_from_slice(key).expect("AES key of the cipher's length");
    let pad = 16 - data.len() % 16;
    let mut out = Vec::with_capacity(16 + data.len() + pad);
    out.extend_from_slice(iv);
    out.extend_from_slice(data);
    out.resize(16 + data.len() + pad, pad as u8);
    let mut chain = *iv;
    for chunk in out[16..].as_chunks_mut::<16>().0 {
        for (byte, previous) in chunk.iter_mut().zip(chain) {
            *byte ^= previous;
        }
        let mut block = aes::Block::default();
        block.copy_from_slice(chunk);
        cipher.encrypt_block(&mut block);
        chunk.copy_from_slice(&block);
        chain.copy_from_slice(&block);
    }
    out
}

impl Cipher {
    /// The crypt filter method, which labels an encrypted item.
    pub(super) fn method(&self) -> Method {
        self.method
    }

    /// Decrypt a string or a stream's data.
    pub(super) fn decrypt(&self, data: &[u8]) -> Result<Vec<u8>> {
        match self.method {
            Method::Identity => Ok(data.to_vec()),
            Method::Rc4 => Ok(rc4(&self.key, data)),
            Method::AesV2 | Method::AesV3 => {
                // An empty string may be written without an initialization vector.
                if data.is_empty() {
                    return Ok(Vec::new());
                }
                if data.len() < 32 {
                    return Err(invalid("AES-encrypted data shorter than two blocks"));
                }
                let (iv, body) = data.split_at(16);
                let mut out = body.to_vec();
                if self.method == Method::AesV2 {
                    cbc_decrypt_no_padding::<Aes128>(&self.key, iv, &mut out)?;
                } else {
                    cbc_decrypt_no_padding::<Aes256>(&self.key, iv, &mut out)?;
                }
                let pad = usize::from(*out.last().unwrap_or(&0));
                if !(1..=16).contains(&pad)
                    || out[out.len() - pad..].iter().any(|&b| b as usize != pad)
                {
                    return Err(invalid("invalid AES padding"));
                }
                out.truncate(out.len() - pad);
                Ok(out)
            }
        }
    }

    /// Encrypt a string or a stream's data. The AES initialization vector is
    /// derived from the key, the object and the data, so a write is reproducible;
    /// only identical data in the same object encrypts identically.
    pub(super) fn encrypt(&self, data: &[u8]) -> Vec<u8> {
        match self.method {
            Method::Identity => data.to_vec(),
            Method::Rc4 => rc4(&self.key, data),
            Method::AesV2 | Method::AesV3 => {
                let mut hasher = Sha256::new();
                hasher.update(&self.key);
                hasher.update(self.reference.0.to_le_bytes());
                hasher.update(self.reference.1.to_le_bytes());
                hasher.update(data);
                let mut iv = [0; 16];
                iv.copy_from_slice(&hasher.finalize()[..16]);
                if self.method == Method::AesV2 {
                    cbc_encrypt::<Aes128>(&self.key, &iv, data)
                } else {
                    cbc_encrypt::<Aes256>(&self.key, &iv, data)
                }
            }
        }
    }

    /// Decrypt every string in `value`, in place.
    pub(super) fn decrypt_strings(&self, value: &mut Value) -> Result<()> {
        self.map_strings(value, 0, &|data| self.decrypt(data))
    }

    /// Encrypt every string in `value`, in place.
    pub(super) fn encrypt_strings(&self, value: &mut Value) -> Result<()> {
        self.map_strings(value, 0, &|data| Ok(self.encrypt(data)))
    }

    fn map_strings(
        &self,
        value: &mut Value,
        depth: usize,
        f: &dyn Fn(&[u8]) -> Result<Vec<u8>>,
    ) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err(invalid("PDF nesting depth limit exceeded"));
        }
        match value {
            Value::Bytes(bytes) => *bytes = f(bytes)?,
            Value::Array(values) => {
                for value in values {
                    self.map_strings(value, depth + 1, f)?;
                }
            }
            Value::Dictionary(dict) => {
                for value in dict.values_mut() {
                    self.map_strings(value, depth + 1, f)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc4_matches_a_known_answer() {
        // RFC 6229 is for longer keys; this is the classic "Key"/"Plaintext" vector.
        assert_eq!(
            rc4(b"Key", b"Plaintext"),
            [0xbb, 0xf3, 0x16, 0xe8, 0xd9, 0x40, 0xaf, 0x0a, 0xd3]
        );
    }

    #[test]
    fn aes_round_trips_with_padding_for_every_length() {
        for method in [Method::AesV2, Method::AesV3] {
            let key = vec![7u8; if method == Method::AesV2 { 16 } else { 32 }];
            let cipher = Cipher {
                method,
                key,
                reference: (12, 0),
            };
            for len in [0usize, 1, 15, 16, 17, 100] {
                let data: Vec<u8> = (0..len as u8).collect();
                let encrypted = cipher.encrypt(&data);
                assert_eq!(encrypted.len(), 16 + (len / 16 + 1) * 16);
                assert_eq!(cipher.decrypt(&encrypted).unwrap(), data);
                // The same data in the same object encrypts the same way.
                assert_eq!(cipher.encrypt(&data), encrypted);
            }
            let encrypted = cipher.encrypt(b"abc");
            assert!(cipher.decrypt(&encrypted[..20]).is_err());
            let mut bad = encrypted.clone();
            *bad.last_mut().unwrap() ^= 0xff;
            assert!(cipher.decrypt(&bad).is_err());
        }
    }

    #[test]
    fn strings_are_mapped_at_any_depth() {
        let cipher = Cipher {
            method: Method::Rc4,
            key: b"k".to_vec(),
            reference: (1, 0),
        };
        let mut value = Value::Array(vec![
            Value::Bytes(b"one".to_vec()),
            Value::Dictionary(Dictionary::from([(
                b"A".to_vec(),
                Value::Array(vec![Value::Bytes(b"two".to_vec()), Value::Integer(3)]),
            )])),
        ]);
        let original = value.clone();
        // RC4 is its own inverse.
        cipher.decrypt_strings(&mut value).unwrap();
        assert_ne!(value, original);
        cipher.decrypt_strings(&mut value).unwrap();
        assert_eq!(value, original);
    }
}
