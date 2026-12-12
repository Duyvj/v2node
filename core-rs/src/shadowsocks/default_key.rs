use md5::{Digest, Md5};

use super::shadowsocks_key::ShadowsocksKey;
use crate::util::allocate_vec;

#[derive(Debug, Clone)]
pub struct DefaultKey {
    key_bytes: Box<[u8]>,
    key_len: usize,
}

impl DefaultKey {
    pub fn new(password: &str, key_len: usize) -> Self {
        Self {
            key_bytes: get_key_bytes(password, key_len),
            key_len,
        }
    }

    /// A key that is already derived from its password ([`password_key`]).
    pub fn from_key_bytes(key_bytes: &[u8]) -> Self {
        Self {
            key_bytes: key_bytes.into(),
            key_len: key_bytes.len(),
        }
    }
}

const SS_SUBKEY_INFO: &[&[u8]] = &[b"ss-subkey"];

struct SliceKeyType<'a>(&'a [u8]);

impl aws_lc_rs::hkdf::KeyType for SliceKeyType<'_> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

/// The AEAD session subkey: HKDF-SHA1 of the master key with the salt, info `ss-subkey`.
pub fn aead_session_key(key_bytes: &[u8], salt: &[u8]) -> Box<[u8]> {
    let mut session_key = allocate_vec(key_bytes.len());
    aws_lc_rs::hkdf::Salt::new(aws_lc_rs::hkdf::HKDF_SHA1_FOR_LEGACY_USE_ONLY, salt)
        .extract(key_bytes)
        .expand(SS_SUBKEY_INFO, SliceKeyType(key_bytes))
        .unwrap()
        .fill(&mut session_key)
        .unwrap();
    session_key.into_boxed_slice()
}

impl ShadowsocksKey for DefaultKey {
    fn create_session_key(&self, salt: &[u8]) -> Box<[u8]> {
        debug_assert_eq!(self.key_len, self.key_bytes.len());
        aead_session_key(&self.key_bytes, salt)
    }
}

/// The AEAD master key of a password: `EVP_BytesToKey` with MD5 (xray's
/// `passwordToCipherKey`).
pub fn password_key(password: &str, cipher_key_len: usize) -> Box<[u8]> {
    get_key_bytes(password, cipher_key_len)
}

fn get_key_bytes(key: &str, cipher_key_len: usize) -> Box<[u8]> {
    // TODO: This is the same as openssl::pkcs5::bytes_to_key.
    // Is it possible not to depend on the md5 crate when openssl is enabled?
    let key = key.as_bytes();
    let mut ret = vec![];
    let mut context = Md5::new();
    loop {
        context.update(key);
        let digest: [u8; 16] = context.finalize().into();
        ret.extend(digest.iter());
        if ret.len() >= cipher_key_len {
            break;
        }
        context = Md5::new();
        context.update(digest);
    }
    ret.truncate(cipher_key_len);
    ret.into_boxed_slice()
}
