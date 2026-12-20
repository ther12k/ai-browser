//! Encrypted persistent cookie jars (#147, ADR-0105).
//!
//! Owner custody only: this module lives in `owner_net`, which is
//! linked only into `browser_shell`, never `tab_renderer`. The
//! renderer never sees a key or a cookie value; there is no
//! plaintext fallback and no password manager.
//!
//! Format v1: a canonical fixed-layout header (magic, version,
//! algorithm ids, profile/partition ids, generation, wrap nonce,
//! wrapped DEK, data nonce, ciphertext length) followed by
//! XChaCha20-Poly1305 ciphertext. The whole header is the data
//! AAD under the `ai-browser/owner-jar/v1` domain. Each durable
//! partition has a random 256-bit DEK wrapped under a per-profile
//! 256-bit KEK that exists only in the OS keyring (Linux Secret
//! Service in v1). No keyring (or a non-Linux platform) means
//! explicit ephemeral mode: saves are reported no-ops and an
//! existing encrypted jar is never overwritten from ephemeral
//! mode. Authentication failure, unknown format, a missing KEK,
//! or a revoked partition refuse the load and preserve the file.
//!
//! Shell/dispatch wiring is deferred (#148/#151): the shell mints
//! and persists the durable ids and hands the expected ids to
//! this store; ids declared inside a jar file are never trusted.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use rand::rngs::OsRng;
use rand::TryRngCore;
use zeroize::Zeroizing;

use crate::{
    Cookie, CookieJar, SameSite, MAX_COOKIES, MAX_COOKIE_PAIR_BYTES, MAX_SET_COOKIE_BYTES,
};

/// Keyring service name for the per-profile KEK (ADR-0105 B1).
/// The account is the hex profile id.
pub const KEK_SERVICE: &str = "ai-browser.profile-kek.v1";

const MAGIC: &[u8; 8] = b"AIBJAR1\0";
const FORMAT_VERSION: u8 = 1;
const AEAD_ID_XCHACHA20_POLY1305: u8 = 1;
const HEADER_LEN: usize = 152;
const TAG_LEN: usize = 16;
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 24;
const WRAPPED_DEK_LEN: usize = KEY_LEN + TAG_LEN;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PLAINTEXT_BYTES: usize = 4 * 1024 * 1024;
const DATA_AAD_DOMAIN: &[u8] = b"ai-browser/owner-jar/v1";
const WRAP_AAD_DOMAIN: &[u8] = b"ai-browser/dek-wrap/v1";
const LOCK_FILE_NAME: &str = ".lock";

/// Errors carry no key, cookie, path-content, or header text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum JarStoreError {
    /// An encrypted jar (or tombstone) exists but the profile KEK
    /// is absent from the keyring. A new KEK is never silently
    /// generated over existing data.
    #[error("profile key missing from keyring")]
    MissingKey,
    /// The keyring is unavailable and an encrypted jar exists, so
    /// loading (or overwriting) it is refused.
    #[error("keyring unavailable")]
    KeyringUnavailable,
    /// The keyring is locked and an encrypted jar exists.
    #[error("keyring locked")]
    KeyringLocked,
    /// The keyring backend failed, or returned a malformed KEK.
    #[error("keyring error")]
    KeyringError,
    /// The partition has a durable tombstone; load/save refuse.
    #[error("partition revoked")]
    Revoked,
    /// Another process holds the exclusive profile lock.
    #[error("profile locked by another process")]
    Locked,
    /// AEAD authentication failed (header, wrap, ciphertext,
    /// nonce, tag, or AAD), or the jar belongs to another
    /// profile/partition. The file is preserved byte-for-byte.
    #[error("jar authentication failed")]
    AuthenticationFailed,
    /// Unknown magic, version, algorithm id, or reserved byte.
    /// No best-effort parse; the file is preserved.
    #[error("unknown jar format")]
    UnknownFormat,
    /// Truncated, oversized, or structurally malformed jar.
    #[error("malformed jar")]
    MalformedJar,
    /// Unsafe directory or file (symlink, wrong mode, wrong
    /// owner, or non-regular). Persistent mode is refused.
    #[error("unsafe profile path")]
    UnsafePath,
    /// A write failed before the rename (including oversized
    /// plaintext). The destination is unchanged and the last
    /// valid file is preserved; cached state still describes it,
    /// so a retry reuses the same next generation.
    #[error("jar write failed")]
    WriteFailed,
    /// The rename (or unlink) already took effect in the live
    /// filesystem, but the directory sync afterwards failed, so
    /// crash durability of the new state is uncertain: after a
    /// crash the previous file may reappear. This is distinct
    /// from `WriteFailed`, where the destination never changed.
    /// The store has already reconciled its cached state to the
    /// new file (adopted generation/DEK, or in-memory
    /// revocation), so a retry is safe and never reuses the
    /// landed generation; a successful retry's directory sync
    /// also covers the earlier rename.
    #[error("jar replaced but directory sync failed; durability uncertain")]
    DurabilityUncertain,
    /// Ephemeral mode must not overwrite an existing jar.
    #[error("ephemeral save would overwrite an existing jar")]
    EphemeralOverwriteRefused,
    /// A jar exists for this partition but this store did not
    /// successfully load or create it; saving would silently
    /// destroy it. Load first.
    #[error("existing jar was not loaded by this store")]
    ExistingJarNotLoaded,
    /// Profile key deletion requires all jars and tombstones to
    /// be gone first (the KEK is deleted last).
    #[error("profile still has jars or tombstones")]
    ProfileNotEmpty,
    /// The OS CSPRNG failed.
    #[error("entropy source failed")]
    EntropyFailed,
}

fn random_bytes<const N: usize>() -> Result<[u8; N], JarStoreError> {
    let mut buf = [0u8; N];
    OsRng
        .try_fill_bytes(&mut buf)
        .map_err(|_| JarStoreError::EntropyFailed)?;
    Ok(buf)
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn from_hex_16(text: &str) -> Option<[u8; 16]> {
    let bytes = text.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 16];
    for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

macro_rules! durable_id {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        ///
        /// Opaque newtype with private fields: minted only from
        /// the OS CSPRNG (or decoded from the shell registry's
        /// strict lowercase hex). A tab id, registry handle,
        /// numeric value, or filesystem path is never a security
        /// identity; the filename derived from the hex id carries
        /// no authority.
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name([u8; 16]);

        impl $name {
            /// Mint a fresh random id. Ids are never reused.
            pub fn mint() -> Result<Self, JarStoreError> {
                Ok(Self(random_bytes::<16>()?))
            }

            /// Strict `[0-9a-f]{32}` decode for shell registry
            /// storage. Anything else is rejected.
            pub fn from_hex(text: &str) -> Option<Self> {
                from_hex_16(text).map(Self)
            }

            pub fn to_hex(&self) -> String {
                to_hex(&self.0)
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}({})", stringify!($name), self.to_hex())
            }
        }
    };
}

durable_id!(
    ProfileId,
    "Durable profile identity: the KEK custody namespace."
);
durable_id!(
    DurablePartitionId,
    "Durable partition identity, bound to the in-memory #144 \
     partition only by shell registration."
);

/// How the keyring failed, without platform detail text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyringFault {
    /// No keyring service is reachable.
    Unavailable,
    /// The keyring exists but is locked / access is denied.
    Locked,
    /// Any other backend failure.
    Backend,
}

impl From<KeyringFault> for JarStoreError {
    fn from(fault: KeyringFault) -> Self {
        match fault {
            KeyringFault::Unavailable => JarStoreError::KeyringUnavailable,
            KeyringFault::Locked => JarStoreError::KeyringLocked,
            KeyringFault::Backend => JarStoreError::KeyringError,
        }
    }
}

/// Injectable keyring backend. Production is the Linux
/// Secret Service backend; tests use an in-memory
/// fake. There is no production mock backend.
pub trait KeyringBackend {
    /// `Ok(None)` means no entry exists. A present secret is
    /// returned zeroizing; the caller length-checks it.
    fn get_secret(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyringFault>;
    fn set_secret(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), KeyringFault>;
    fn delete_secret(&self, service: &str, account: &str) -> Result<(), KeyringFault>;
}

/// Backend for platforms with no supported keyring in v1:
/// always unavailable, so the store is explicitly ephemeral.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableBackend;

impl KeyringBackend for UnavailableBackend {
    fn get_secret(
        &self,
        _service: &str,
        _account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyringFault> {
        Err(KeyringFault::Unavailable)
    }

    fn set_secret(
        &self,
        _service: &str,
        _account: &str,
        _secret: &[u8],
    ) -> Result<(), KeyringFault> {
        Err(KeyringFault::Unavailable)
    }

    fn delete_secret(&self, _service: &str, _account: &str) -> Result<(), KeyringFault> {
        Err(KeyringFault::Unavailable)
    }
}

/// Production backend: Linux Secret Service via the `keyring`
/// crate (sync-secret-service; the mock store is never selected
/// because this crate is a Linux-only dependency with the Secret
/// Service store enabled).
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, Default)]
pub struct SecretServiceBackend;

#[cfg(target_os = "linux")]
fn map_keyring_error(err: keyring::Error) -> KeyringFault {
    match err {
        keyring::Error::NoStorageAccess(_) => KeyringFault::Locked,
        keyring::Error::PlatformFailure(_) => KeyringFault::Unavailable,
        _ => KeyringFault::Backend,
    }
}

#[cfg(target_os = "linux")]
impl KeyringBackend for SecretServiceBackend {
    fn get_secret(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyringFault> {
        let entry = keyring::Entry::new(service, account).map_err(map_keyring_error)?;
        match entry.get_secret() {
            Ok(secret) => Ok(Some(Zeroizing::new(secret))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(map_keyring_error(err)),
        }
    }

    fn set_secret(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), KeyringFault> {
        let entry = keyring::Entry::new(service, account).map_err(map_keyring_error)?;
        entry.set_secret(secret).map_err(map_keyring_error)
    }

    fn delete_secret(&self, service: &str, account: &str) -> Result<(), KeyringFault> {
        let entry = keyring::Entry::new(service, account).map_err(map_keyring_error)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(map_keyring_error(err)),
        }
    }
}

/// Whether this store persists encrypted jars or is explicitly
/// ephemeral (keyring unavailable/locked with no jar present, or
/// an unsupported platform).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreMode {
    Persistent,
    Ephemeral,
}

/// Result of a save: persisted to disk, or an ephemeral no-op
/// (nothing was written).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveOutcome {
    Persisted,
    Ephemeral,
}

// ---------------------------------------------------------------------------
// Canonical plaintext codec (manual binary, no serde; ADR-0105 B2)
// ---------------------------------------------------------------------------

fn encode_jar(jar: &CookieJar) -> Result<Zeroizing<Vec<u8>>, JarStoreError> {
    let mut cookies: Vec<&Cookie> = jar.cookies.iter().collect();
    cookies.sort_by_key(|c| c.creation_seq);
    if cookies.len() > MAX_COOKIES {
        return Err(JarStoreError::WriteFailed);
    }
    let mut out = Vec::new();
    out.extend_from_slice(&jar.next_seq.to_le_bytes());
    out.extend_from_slice(&(cookies.len() as u16).to_le_bytes());
    for cookie in cookies {
        if cookie.name.len() + cookie.value.len() > MAX_COOKIE_PAIR_BYTES {
            return Err(JarStoreError::WriteFailed);
        }
        for field in [&cookie.name, &cookie.value, &cookie.domain, &cookie.path] {
            if field.len() > MAX_SET_COOKIE_BYTES {
                return Err(JarStoreError::WriteFailed);
            }
            out.extend_from_slice(&(field.len() as u16).to_le_bytes());
            out.extend_from_slice(field.as_bytes());
        }
        let mut flags = 0u8;
        if cookie.host_only {
            flags |= 0b001;
        }
        if cookie.secure {
            flags |= 0b010;
        }
        if cookie.http_only {
            flags |= 0b100;
        }
        out.push(flags);
        out.push(match cookie.same_site {
            SameSite::Strict => 0,
            SameSite::Lax => 1,
            SameSite::None => 2,
        });
        match cookie.expires_at {
            Some(expiry) => {
                out.push(1);
                out.extend_from_slice(&expiry.to_le_bytes());
            }
            None => {
                out.push(0);
                out.extend_from_slice(&0u64.to_le_bytes());
            }
        }
        out.extend_from_slice(&cookie.creation_seq.to_le_bytes());
    }
    if out.len() > MAX_PLAINTEXT_BYTES {
        return Err(JarStoreError::WriteFailed);
    }
    Ok(Zeroizing::new(out))
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], JarStoreError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or(JarStoreError::MalformedJar)?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, JarStoreError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, JarStoreError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, JarStoreError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    /// Length-prefixed field, bounds-checked against the #141
    /// caps before allocating.
    fn field(&mut self) -> Result<String, JarStoreError> {
        let len = self.u16()? as usize;
        if len > MAX_SET_COOKIE_BYTES {
            return Err(JarStoreError::MalformedJar);
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(str::to_string)
            .map_err(|_| JarStoreError::MalformedJar)
    }
}

fn decode_jar(bytes: &[u8]) -> Result<CookieJar, JarStoreError> {
    if bytes.len() > MAX_PLAINTEXT_BYTES {
        return Err(JarStoreError::MalformedJar);
    }
    let mut reader = Reader { bytes, pos: 0 };
    let next_seq = reader.u64()?;
    let count = reader.u16()? as usize;
    if count > MAX_COOKIES {
        return Err(JarStoreError::MalformedJar);
    }
    let mut cookies = Vec::with_capacity(count);
    let mut last_seq = 0u64;
    for _ in 0..count {
        let name = reader.field()?;
        let value = reader.field()?;
        let domain = reader.field()?;
        let path = reader.field()?;
        if name.is_empty()
            || name.len() + value.len() > MAX_COOKIE_PAIR_BYTES
            || name.bytes().any(|b| b <= b' ' || b == b'=' || b == b';')
            || value.bytes().any(|b| b < b' ' || b == 0x7f || b == b';')
            || domain.is_empty()
            || domain.bytes().any(|b| b <= b' ' || b == 0x7f)
            || !path.starts_with('/')
            || path.bytes().any(|b| b < b' ' || b == 0x7f)
        {
            return Err(JarStoreError::MalformedJar);
        }
        let flags = reader.u8()?;
        if flags & !0b111 != 0 {
            return Err(JarStoreError::MalformedJar);
        }
        let same_site = match reader.u8()? {
            0 => SameSite::Strict,
            1 => SameSite::Lax,
            2 => SameSite::None,
            _ => return Err(JarStoreError::MalformedJar),
        };
        let expires_at = match reader.u8()? {
            0 => {
                if reader.u64()? != 0 {
                    return Err(JarStoreError::MalformedJar);
                }
                None
            }
            1 => Some(reader.u64()?),
            _ => return Err(JarStoreError::MalformedJar),
        };
        let creation_seq = reader.u64()?;
        if creation_seq == 0 || creation_seq <= last_seq || creation_seq > next_seq {
            return Err(JarStoreError::MalformedJar);
        }
        last_seq = creation_seq;
        if cookies
            .iter()
            .any(|c: &Cookie| c.name == name && c.domain == domain && c.path == path)
        {
            return Err(JarStoreError::MalformedJar);
        }
        cookies.push(Cookie {
            name,
            value,
            domain,
            host_only: flags & 0b001 != 0,
            path,
            secure: flags & 0b010 != 0,
            http_only: flags & 0b100 != 0,
            same_site,
            expires_at,
            creation_seq,
        });
    }
    if reader.pos != bytes.len() {
        return Err(JarStoreError::MalformedJar);
    }
    Ok(CookieJar { cookies, next_seq })
}

// ---------------------------------------------------------------------------
// Format v1 encryption (ADR-0105 B1/B2)
// ---------------------------------------------------------------------------

fn wrap_aad(profile: ProfileId, partition: DurablePartitionId, generation: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(WRAP_AAD_DOMAIN.len() + 16 + 16 + 8);
    aad.extend_from_slice(WRAP_AAD_DOMAIN);
    aad.extend_from_slice(&profile.0);
    aad.extend_from_slice(&partition.0);
    aad.extend_from_slice(&generation.to_le_bytes());
    aad
}

fn aead_encrypt(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, JarStoreError> {
    XChaCha20Poly1305::new(Key::from_slice(key))
        .encrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| JarStoreError::WriteFailed)
}

fn aead_decrypt(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    ciphertext: &[u8],
    aad: &[u8],
) -> Result<Zeroizing<Vec<u8>>, JarStoreError> {
    XChaCha20Poly1305::new(Key::from_slice(key))
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| JarStoreError::AuthenticationFailed)
}

/// Parameters for assembling a complete jar file. Key/nonce
/// injection points are crate-private and exist for the
/// known-answer test; production callers generate fresh random
/// nonces per encryption.
struct BlobParams<'a> {
    profile: ProfileId,
    partition: DurablePartitionId,
    generation: u64,
    kek: &'a [u8; KEY_LEN],
    dek: &'a [u8; KEY_LEN],
    wrap_nonce: &'a [u8; NONCE_LEN],
    data_nonce: &'a [u8; NONCE_LEN],
    plaintext: &'a [u8],
}

fn encrypt_blob(params: &BlobParams<'_>) -> Result<Vec<u8>, JarStoreError> {
    let BlobParams {
        profile,
        partition,
        generation,
        kek,
        dek,
        wrap_nonce,
        data_nonce,
        plaintext,
    } = *params;
    let wrapped_dek = aead_encrypt(
        kek,
        wrap_nonce,
        dek,
        &wrap_aad(profile, partition, generation),
    )?;
    debug_assert_eq!(wrapped_dek.len(), WRAPPED_DEK_LEN);
    let ciphertext_len = plaintext
        .len()
        .checked_add(TAG_LEN)
        .filter(|len| *len <= u32::MAX as usize)
        .ok_or(JarStoreError::WriteFailed)?;
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(MAGIC);
    header.push(FORMAT_VERSION);
    header.push(AEAD_ID_XCHACHA20_POLY1305);
    header.push(AEAD_ID_XCHACHA20_POLY1305);
    header.push(0); // reserved
    header.extend_from_slice(&profile.0);
    header.extend_from_slice(&partition.0);
    header.extend_from_slice(&generation.to_le_bytes());
    header.extend_from_slice(wrap_nonce);
    header.extend_from_slice(&wrapped_dek);
    header.extend_from_slice(data_nonce);
    header.extend_from_slice(&(ciphertext_len as u32).to_le_bytes());
    debug_assert_eq!(header.len(), HEADER_LEN);
    // Data AAD: domain + the whole canonical header (which binds
    // profile, partition, and generation).
    let mut aad = Vec::with_capacity(DATA_AAD_DOMAIN.len() + HEADER_LEN);
    aad.extend_from_slice(DATA_AAD_DOMAIN);
    aad.extend_from_slice(&header);
    let ciphertext = aead_encrypt(dek, data_nonce, plaintext, &aad)?;
    let mut blob = header;
    blob.extend_from_slice(&ciphertext);
    Ok(blob)
}

struct ParsedHeader {
    generation: u64,
    wrap_nonce: [u8; NONCE_LEN],
    wrapped_dek: [u8; WRAPPED_DEK_LEN],
    data_nonce: [u8; NONCE_LEN],
}

/// Parse and validate the header against the expected ids. The
/// file's self-declared ids are never trusted: they must equal
/// the expected ids before any unwrap is attempted.
fn parse_header(
    bytes: &[u8],
    profile: ProfileId,
    partition: DurablePartitionId,
) -> Result<ParsedHeader, JarStoreError> {
    if bytes.len() < HEADER_LEN + TAG_LEN {
        return Err(JarStoreError::MalformedJar);
    }
    if &bytes[0..8] != MAGIC
        || bytes[8] != FORMAT_VERSION
        || bytes[9] != AEAD_ID_XCHACHA20_POLY1305
        || bytes[10] != AEAD_ID_XCHACHA20_POLY1305
        || bytes[11] != 0
    {
        return Err(JarStoreError::UnknownFormat);
    }
    if bytes[12..28] != profile.0 || bytes[28..44] != partition.0 {
        return Err(JarStoreError::AuthenticationFailed);
    }
    let generation = u64::from_le_bytes(bytes[44..52].try_into().unwrap());
    if generation == 0 {
        return Err(JarStoreError::MalformedJar);
    }
    let ciphertext_len = u32::from_le_bytes(bytes[148..152].try_into().unwrap()) as usize;
    if ciphertext_len < TAG_LEN || ciphertext_len != bytes.len() - HEADER_LEN {
        return Err(JarStoreError::MalformedJar);
    }
    Ok(ParsedHeader {
        generation,
        wrap_nonce: bytes[52..76].try_into().unwrap(),
        wrapped_dek: bytes[76..124].try_into().unwrap(),
        data_nonce: bytes[124..148].try_into().unwrap(),
    })
}

/// Result of unwrapping and decrypting a jar blob. The DEK is
/// retained zeroizing by the store for later saves.
struct DecryptedBlob {
    plaintext: Zeroizing<Vec<u8>>,
    dek: Zeroizing<[u8; KEY_LEN]>,
    generation: u64,
}

fn decrypt_blob(
    bytes: &[u8],
    profile: ProfileId,
    partition: DurablePartitionId,
    kek: &[u8; KEY_LEN],
) -> Result<DecryptedBlob, JarStoreError> {
    let header = parse_header(bytes, profile, partition)?;
    let dek_plain = aead_decrypt(
        kek,
        &header.wrap_nonce,
        &header.wrapped_dek,
        &wrap_aad(profile, partition, header.generation),
    )?;
    let dek: [u8; KEY_LEN] = dek_plain
        .as_slice()
        .try_into()
        .map_err(|_| JarStoreError::AuthenticationFailed)?;
    let dek = Zeroizing::new(dek);
    let mut aad = Vec::with_capacity(DATA_AAD_DOMAIN.len() + HEADER_LEN);
    aad.extend_from_slice(DATA_AAD_DOMAIN);
    aad.extend_from_slice(&bytes[..HEADER_LEN]);
    let plaintext = aead_decrypt(&dek, &header.data_nonce, &bytes[HEADER_LEN..], &aad)?;
    Ok(DecryptedBlob {
        plaintext,
        dek,
        generation: header.generation,
    })
}

// ---------------------------------------------------------------------------
// Filesystem discipline (ADR-0105 B5): 0700 directory, 0600 files,
// owner == effective UID on every opened object, O_NOFOLLOW,
// same-directory temp + fsync + rename + directory fsync.
// Filenames derive only from validated hex ids.
// ---------------------------------------------------------------------------

fn jar_file_name(partition: DurablePartitionId) -> String {
    format!("{}.jar", partition.to_hex())
}

fn tombstone_file_name(partition: DurablePartitionId) -> String {
    format!("{}.revoked", partition.to_hex())
}

/// Exact tombstone record: profile_id || partition_id ||
/// generation (u64 LE, always >= 1 as written). No secrets, so
/// it can be written with the keyring down — but it is still
/// evidence that condemns ciphertext, so readers require this
/// exact shape with matching ids before trusting it (see
/// `validate_tombstone_record`).
const TOMBSTONE_LEN: usize = 40;

fn tombstone_bytes(
    profile: ProfileId,
    partition: DurablePartitionId,
    generation: u64,
) -> [u8; TOMBSTONE_LEN] {
    let mut out = [0u8; TOMBSTONE_LEN];
    out[..16].copy_from_slice(&profile.0);
    out[16..32].copy_from_slice(&partition.0);
    out[32..].copy_from_slice(&generation.to_le_bytes());
    out
}

fn is_id_file_name(name: &str, suffix: &str) -> bool {
    name.strip_suffix(suffix)
        .is_some_and(|stem| from_hex_16(stem).is_some())
}

fn is_temp_file_name(name: &str) -> bool {
    // `<32-hex>.tmp-<16-hex>`
    let Some((stem, rest)) = name.split_once(".tmp-") else {
        return false;
    };
    from_hex_16(stem).is_some()
        && rest.len() == 16
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(unix)]
fn mode_of(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

/// Expected owner of every profile object. On Unix this is the
/// process effective UID; the value is injectable (crate-private
/// open path) so ownership-mismatch refusal is testable without
/// a second user. Non-Unix v1 has no UID concept (and no
/// persistent mode), so the check is vacuous there.
#[cfg(unix)]
type Uid = u32;
#[cfg(not(unix))]
type Uid = ();

fn effective_uid() -> Uid {
    // SAFETY: geteuid takes no arguments and cannot fail.
    #[cfg(unix)]
    let uid = unsafe { libc::geteuid() };
    #[cfg(not(unix))]
    let uid = ();
    uid
}

/// Refuse an object not owned by the expected effective UID.
/// Called on the opened object (fstat) wherever one is opened,
/// before any read, write, lock, or cleanup of it.
fn check_owner(metadata: &std::fs::Metadata, expected_uid: Uid) -> Result<(), JarStoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != expected_uid {
            return Err(JarStoreError::UnsafePath);
        }
    }
    #[cfg(not(unix))]
    let _ = (metadata, expected_uid);
    Ok(())
}

fn validate_existing_dir(dir: &Path, expected_uid: Uid) -> Result<(), JarStoreError> {
    let metadata = std::fs::symlink_metadata(dir).map_err(|_| JarStoreError::UnsafePath)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(JarStoreError::UnsafePath);
    }
    // Tighten-or-refuse: refuse, never silently chmod or chown a
    // foreign directory.
    check_owner(&metadata, expected_uid)?;
    #[cfg(unix)]
    {
        if mode_of(&metadata) != 0o700 {
            return Err(JarStoreError::UnsafePath);
        }
        // Re-validate the opened object itself (O_NOFOLLOW +
        // O_DIRECTORY), so the owner/mode decision binds to the
        // directory we are about to use, not only to the path.
        use std::os::unix::fs::OpenOptionsExt;
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(dir)
            .map_err(|_| JarStoreError::UnsafePath)?;
        let opened = opened.metadata().map_err(|_| JarStoreError::UnsafePath)?;
        if !opened.is_dir() || mode_of(&opened) != 0o700 {
            return Err(JarStoreError::UnsafePath);
        }
        check_owner(&opened, expected_uid)?;
    }
    Ok(())
}

fn ensure_dir(dir: &Path, expected_uid: Uid) -> Result<(), JarStoreError> {
    match std::fs::symlink_metadata(dir) {
        Ok(_) => return validate_existing_dir(dir, expected_uid),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(JarStoreError::UnsafePath),
    }
    // Create parents first so the profile directory itself is
    // created by us (and only then chmodded to exactly 0700).
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|_| JarStoreError::WriteFailed)?;
    }
    // `mut` only where the unix mode is set below; on Windows
    // the builder is used as-is and `-D warnings` rejects it.
    #[cfg(unix)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(|_| JarStoreError::WriteFailed)?;
            }
            validate_existing_dir(dir, expected_uid)
        }
        // Lost a creation race: validate as a foreign directory,
        // never chmod it.
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            validate_existing_dir(dir, expected_uid)
        }
        Err(_) => Err(JarStoreError::WriteFailed),
    }
}

fn sync_dir(dir: &Path) -> Result<(), JarStoreError> {
    #[cfg(unix)]
    {
        File::open(dir)
            .and_then(|file| file.sync_all())
            .map_err(|_| JarStoreError::WriteFailed)?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Directory-sync boundary, injectable on the store so tests can
/// fault-inject exactly at the post-rename sync. Production is
/// always `sync_dir`.
type DirSyncFn = fn(&Path) -> Result<(), JarStoreError>;

/// Open (creating if needed) the profile lock file and take the
/// exclusive non-blocking `flock` for the store lifetime.
fn acquire_lock(dir: &Path, expected_uid: Uid) -> Result<File, JarStoreError> {
    let path = dir.join(LOCK_FILE_NAME);
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    // O_EXCL first so a file we created can be fchmodded to
    // exactly 0600; a pre-existing file is validated, not fixed.
    let created = options
        .create_new(true)
        .open(&path)
        .map(|file| (file, true));
    let (file, created) = match created {
        Ok(pair) => pair,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            options.create_new(false);
            (
                options.open(&path).map_err(|_| JarStoreError::UnsafePath)?,
                false,
            )
        }
        Err(_) => return Err(JarStoreError::UnsafePath),
    };
    let metadata = file.metadata().map_err(|_| JarStoreError::UnsafePath)?;
    if !metadata.is_file() {
        return Err(JarStoreError::UnsafePath);
    }
    // Owner of the opened lock object, before chmod or flock: a
    // foreign-owned lock file is never locked or written.
    check_owner(&metadata, expected_uid)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if created {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|_| JarStoreError::UnsafePath)?;
        } else if mode_of(&metadata) != 0o600 {
            return Err(JarStoreError::UnsafePath);
        }
        use std::os::unix::io::AsRawFd;
        // SAFETY: fd is owned by `file`, which outlives the call.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let errno = std::io::Error::last_os_error().raw_os_error();
            if errno == Some(libc::EWOULDBLOCK) {
                return Err(JarStoreError::Locked);
            }
            return Err(JarStoreError::UnsafePath);
        }
    }
    #[cfg(not(unix))]
    let _ = created;
    Ok(file)
}

/// Read a jar file safely. `Ok(None)` = absent. Symlink,
/// non-regular, or wrong-mode files refuse; oversized files are
/// rejected from metadata before reading and again after.
fn read_jar_file(path: &Path, expected_uid: Uid) -> Result<Option<Vec<u8>>, JarStoreError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(JarStoreError::UnsafePath),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(JarStoreError::UnsafePath);
    }
    check_owner(&metadata, expected_uid)?;
    #[cfg(unix)]
    if mode_of(&metadata) != 0o600 {
        return Err(JarStoreError::UnsafePath);
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(JarStoreError::MalformedJar);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|_| JarStoreError::UnsafePath)?;
    let opened = file.metadata().map_err(|_| JarStoreError::UnsafePath)?;
    if !opened.is_file() || opened.len() > MAX_FILE_BYTES {
        return Err(JarStoreError::MalformedJar);
    }
    // Owner/mode of the opened object, before reading any byte;
    // dev+ino must match the path check, so a swap between the
    // two cannot substitute a different file.
    check_owner(&opened, expected_uid)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if mode_of(&opened) != 0o600
            || opened.dev() != metadata.dev()
            || opened.ino() != metadata.ino()
        {
            return Err(JarStoreError::UnsafePath);
        }
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| JarStoreError::UnsafePath)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(JarStoreError::MalformedJar);
    }
    Ok(Some(bytes))
}

/// Existence probe that fails closed: only `NotFound` means
/// absent; any other lookup error propagates as `UnsafePath`
/// instead of being read as "no jar / no tombstone".
fn file_exists(path: &Path) -> Result<bool, JarStoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(JarStoreError::UnsafePath),
    }
}

/// Validate an existing profile object (atomic-write
/// destination or tombstone) and report whether it is present.
/// Absent is `Ok(false)`; a present object must be a
/// non-symlink regular file, owned by the expected UID, with
/// mode exactly `0600` — the same discipline as the read path.
/// A foreign, symlinked, non-regular, or wrong-mode object is
/// never renamed over, trusted as a tombstone, or used to
/// justify deleting ciphertext (which would silently destroy
/// data on the say-so of an object we do not own or trust),
/// and a lookup error other than `NotFound` propagates instead
/// of being treated as absent.
fn validate_existing_regular_file(path: &Path, expected_uid: Uid) -> Result<bool, JarStoreError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(JarStoreError::UnsafePath),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(JarStoreError::UnsafePath);
    }
    check_owner(&metadata, expected_uid)?;
    #[cfg(unix)]
    if mode_of(&metadata) != 0o600 {
        return Err(JarStoreError::UnsafePath);
    }
    Ok(true)
}

/// Validate an existing atomic-write destination before it is
/// replaced. Absent is fine (first write); a present destination
/// must pass [`validate_existing_regular_file`].
fn validate_existing_destination(path: &Path, expected_uid: Uid) -> Result<(), JarStoreError> {
    validate_existing_regular_file(path, expected_uid).map(|_| ())
}

/// Validate a tombstone as evidence, not just as a file:
/// metadata discipline (via `read_jar_file`: non-symlink
/// regular file, expected owner, mode `0600`, opened-object
/// identity) plus the exact record shape — `TOMBSTONE_LEN`
/// bytes naming this profile and this partition with a
/// generation >= 1. Absent is `Ok(false)`; a present but
/// malformed or mismatched marker is `UnsafePath`, so callers
/// preserve the jar and fail closed instead of deleting
/// ciphertext on damaged or unrelated evidence. This is a
/// data-integrity check, not protection against a writer with
/// the same OS identity who can forge a well-formed record.
fn validate_tombstone_record(
    dir: &Path,
    profile: ProfileId,
    partition: DurablePartitionId,
    expected_uid: Uid,
) -> Result<bool, JarStoreError> {
    let path = dir.join(tombstone_file_name(partition));
    let bytes = match read_jar_file(&path, expected_uid) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(false),
        // Oversized marker: same fail-closed refusal as any
        // other unsafe tombstone evidence.
        Err(JarStoreError::MalformedJar) => return Err(JarStoreError::UnsafePath),
        Err(err) => return Err(err),
    };
    if bytes.len() != TOMBSTONE_LEN
        || bytes[..16] != profile.0[..]
        || bytes[16..32] != partition.0[..]
        || u64::from_le_bytes(bytes[32..].try_into().unwrap_or([0; 8])) == 0
    {
        return Err(JarStoreError::UnsafePath);
    }
    Ok(true)
}

/// Atomic write: same-directory temp (`O_CREAT|O_EXCL`, 0600),
/// write all, fsync file, rename over target, fsync directory.
/// Plaintext is never written to any temp file; callers pass
/// ciphertext or tombstone bytes only.
///
/// Failure phase is part of the contract: anything before the
/// rename leaves the destination unchanged and removes the temp
/// (`WriteFailed`, or `UnsafePath` when the directory or an
/// existing destination fails owner/type/mode validation); a
/// directory-sync failure after the rename is
/// `DurabilityUncertain` (destination already replaced in the
/// live filesystem, only crash durability in doubt). Callers
/// reconcile cached state on the latter, never on the former.
///
/// An existing destination (jar on save, tombstone on revoke)
/// is validated before replacement — once before the temp is
/// created and again immediately before the rename — so a
/// wrong-owner, wrong-mode, symlinked, or non-regular object
/// at the destination is preserved, never renamed over.
fn atomic_write(
    dir: &Path,
    final_name: &str,
    bytes: &[u8],
    expected_uid: Uid,
    sync: DirSyncFn,
) -> Result<(), JarStoreError> {
    // Owner/mode of the directory before creating anything in it.
    validate_existing_dir(dir, expected_uid)?;
    // Owner/type/mode of an existing destination before writing
    // anything that would replace it.
    let final_path = dir.join(final_name);
    validate_existing_destination(&final_path, expected_uid)?;
    let stem = final_name
        .strip_suffix(".jar")
        .or_else(|| final_name.strip_suffix(".revoked"))
        .unwrap_or(final_name);
    let mut last_err = JarStoreError::WriteFailed;
    for _ in 0..8 {
        let temp_name = format!("{stem}.tmp-{}", to_hex(&random_bytes::<8>()?));
        let temp_path = dir.join(&temp_name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = match options.open(&temp_path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(JarStoreError::WriteFailed),
        };
        // Owner of the opened temp object before writing to it.
        // (We created it O_EXCL, so a mismatch means the expected
        // UID is not ours; refuse rather than write.)
        let temp_metadata = match file.metadata() {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => {
                let _ = std::fs::remove_file(&temp_path);
                return Err(JarStoreError::WriteFailed);
            }
        };
        if let Err(err) = check_owner(&temp_metadata, expected_uid) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(err);
        }
        let mut renamed = false;
        let write_result = (|| -> Result<(), JarStoreError> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(|_| JarStoreError::WriteFailed)?;
            }
            file.write_all(bytes)
                .map_err(|_| JarStoreError::WriteFailed)?;
            file.sync_all().map_err(|_| JarStoreError::WriteFailed)?;
            drop(file);
            // Re-validate the destination immediately before the
            // rename: an object swapped in since the first check
            // (wrong owner/mode, symlink, non-regular) is
            // preserved and the temp is removed by the caller.
            validate_existing_destination(&final_path, expected_uid)?;
            std::fs::rename(&temp_path, &final_path).map_err(|_| JarStoreError::WriteFailed)?;
            renamed = true;
            // Post-rename: the destination has changed. A sync
            // failure here must not be reported as if the old
            // file were still in place.
            sync(dir).map_err(|_| JarStoreError::DurabilityUncertain)
        })();
        match write_result {
            Ok(()) => return Ok(()),
            Err(err) => {
                if !renamed {
                    let _ = std::fs::remove_file(&temp_path);
                }
                last_err = err;
                // Only temp-name collisions retry; other failures
                // report with their phase (see above).
                return Err(last_err);
            }
        }
    }
    Err(last_err)
}

fn delete_file(
    dir: &Path,
    name: &str,
    expected_uid: Uid,
    sync: DirSyncFn,
) -> Result<(), JarStoreError> {
    let path = dir.join(name);
    // Owner/type of the unlink target before cleanup: a foreign
    // or non-regular object is never deleted by us. An owned
    // symlink may be unlinked (unlink never follows it).
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_file() && !metadata.file_type().is_symlink() {
                return Err(JarStoreError::UnsafePath);
            }
            check_owner(&metadata, expected_uid)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(JarStoreError::UnsafePath),
    }
    match std::fs::remove_file(&path) {
        // Unlink already visible; sync failure is the same
        // post-change durability uncertainty as after a rename.
        Ok(()) => sync(dir).map_err(|_| JarStoreError::DurabilityUncertain),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(JarStoreError::WriteFailed),
    }
}

struct DirEvidence {
    has_jar: bool,
    has_tombstone: bool,
}

/// Sweep stray temps and orphan ciphertext left by interrupted
/// revocation (tombstone present, jar still present), then report
/// what evidence remains. Runs under the profile lock.
///
/// A matching `.revoked` name alone never justifies deleting
/// ciphertext: every tombstone is validated as evidence before
/// anything is removed — metadata (non-symlink regular file,
/// expected owner, mode `0600`) and the exact record shape
/// naming this profile and the partition in its filename. An
/// unsafe, malformed, or mismatched tombstone refuses the
/// whole sweep with `UnsafePath`, preserving both the
/// tombstone and the jar (and any stray temps) for deliberate
/// recovery; ciphertext is deleted only next to a validated
/// tombstone record.
fn sweep_and_scan(
    dir: &Path,
    profile: ProfileId,
    expected_uid: Uid,
) -> Result<DirEvidence, JarStoreError> {
    // Directory owner/mode before scanning or cleaning anything.
    validate_existing_dir(dir, expected_uid)?;
    let entries = std::fs::read_dir(dir).map_err(|_| JarStoreError::UnsafePath)?;
    let mut jars: HashSet<String> = HashSet::new();
    let mut tombstones: HashSet<String> = HashSet::new();
    let mut temps: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| JarStoreError::UnsafePath)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_temp_file_name(&name) {
            temps.push(entry.path());
        } else if is_id_file_name(&name, ".jar") {
            jars.insert(name.trim_end_matches(".jar").to_string());
        } else if is_id_file_name(&name, ".revoked") {
            tombstones.insert(name.trim_end_matches(".revoked").to_string());
        }
    }
    // Validate every tombstone before deleting anything: only
    // a complete record for this profile and the partition in
    // its filename, in a non-symlink regular file owned by the
    // expected UID with mode 0600, may condemn its jar. An
    // unsafe or malformed tombstone (planted symlink,
    // directory, wrong mode/owner, damaged or mismatched
    // record) refuses the sweep and preserves both objects; a
    // marker that vanished between scan and validation is
    // absent evidence and likewise refuses.
    for stem in &tombstones {
        let partition = DurablePartitionId::from_hex(stem).ok_or(JarStoreError::UnsafePath)?;
        if !validate_tombstone_record(dir, profile, partition, expected_uid)? {
            return Err(JarStoreError::UnsafePath);
        }
    }
    // Validate every cleanup candidate (stray temps and orphan
    // ciphertext next to a validated tombstone) before deleting
    // any of them: a foreign-owned or non-regular candidate
    // refuses the whole sweep with nothing removed. (An owned
    // symlink may be unlinked; unlink never follows it.)
    let orphans: Vec<PathBuf> = jars
        .intersection(&tombstones)
        .map(|stem| dir.join(format!("{stem}.jar")))
        .collect();
    for candidate in temps.iter().chain(orphans.iter()) {
        let metadata =
            std::fs::symlink_metadata(candidate).map_err(|_| JarStoreError::UnsafePath)?;
        if !metadata.is_file() && !metadata.file_type().is_symlink() {
            return Err(JarStoreError::UnsafePath);
        }
        check_owner(&metadata, expected_uid)?;
    }
    let mut swept = false;
    for candidate in temps.iter().chain(orphans.iter()) {
        if std::fs::remove_file(candidate).is_ok() {
            swept = true;
        }
    }
    if swept {
        let _ = sync_dir(dir);
    }
    Ok(DirEvidence {
        has_jar: jars.iter().any(|stem| !tombstones.contains(stem)),
        has_tombstone: !tombstones.is_empty(),
    })
}

// ---------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------

struct PartitionState {
    dek: Zeroizing<[u8; KEY_LEN]>,
    generation: u64,
}

/// Encrypted persistent jar store for one profile. Holds the
/// exclusive profile lock for its lifetime; DEKs are retained
/// zeroizing per loaded/created partition, the KEK is fetched
/// from the keyring per load/save and dropped after use.
pub struct EncryptedJarStore<B: KeyringBackend> {
    dir: PathBuf,
    profile: ProfileId,
    backend: B,
    mode: StoreMode,
    /// Expected owner (effective UID) enforced on the directory,
    /// lock, jar, temp, and cleanup targets.
    expected_uid: Uid,
    /// Directory-sync boundary (production: `sync_dir`).
    dir_sync: DirSyncFn,
    _lock: File,
    revoked: HashSet<DurablePartitionId>,
    states: HashMap<DurablePartitionId, PartitionState>,
    loaded_or_created: HashSet<DurablePartitionId>,
}

impl<B: KeyringBackend> std::fmt::Debug for EncryptedJarStore<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptedJarStore")
            .field("profile", &self.profile)
            .field("mode", &self.mode)
            .field("partitions", &self.states.len())
            .finish_non_exhaustive()
    }
}

impl<B: KeyringBackend> EncryptedJarStore<B> {
    /// Open the profile store, determining persistent vs explicit
    /// ephemeral mode from keyring availability and on-disk
    /// evidence (ADR-0105 B3):
    ///
    /// - KEK present (exactly 32 bytes): persistent.
    /// - KEK absent and no jar/tombstone evidence (fresh
    ///   profile): a KEK is created in the keyring; if the
    ///   keyring is unavailable/locked, explicit ephemeral.
    /// - KEK absent but evidence exists: `MissingKey` — a new
    ///   KEK is never generated over existing data.
    /// - Keyring unavailable/locked with a jar present: refuse.
    ///   With no jar present: explicit ephemeral.
    /// - Backend error or malformed KEK: refuse.
    pub fn open(dir: &Path, profile: ProfileId, backend: B) -> Result<Self, JarStoreError> {
        Self::open_with_expected_uid(dir, profile, backend, effective_uid())
    }

    /// `open` with an injectable expected owner UID, so
    /// ownership-mismatch refusal is testable without a second
    /// user. Production always passes the effective UID.
    fn open_with_expected_uid(
        dir: &Path,
        profile: ProfileId,
        backend: B,
        expected_uid: Uid,
    ) -> Result<Self, JarStoreError> {
        ensure_dir(dir, expected_uid)?;
        let lock = acquire_lock(dir, expected_uid)?;
        let evidence = sweep_and_scan(dir, profile, expected_uid)?;
        let account = profile.to_hex();
        let mode = match backend.get_secret(KEK_SERVICE, &account) {
            Ok(Some(kek)) => {
                if kek.len() != KEY_LEN {
                    return Err(JarStoreError::KeyringError);
                }
                StoreMode::Persistent
            }
            Ok(None) => {
                if evidence.has_jar || evidence.has_tombstone {
                    return Err(JarStoreError::MissingKey);
                }
                // Fresh profile: create the KEK. It is stored
                // only in the keyring, never on disk.
                let kek = Zeroizing::new(random_bytes::<KEY_LEN>()?);
                match backend.set_secret(KEK_SERVICE, &account, &*kek) {
                    Ok(()) => StoreMode::Persistent,
                    Err(KeyringFault::Unavailable | KeyringFault::Locked) => StoreMode::Ephemeral,
                    Err(KeyringFault::Backend) => return Err(JarStoreError::KeyringError),
                }
            }
            Err(fault @ (KeyringFault::Unavailable | KeyringFault::Locked)) => {
                if evidence.has_jar {
                    return Err(fault.into());
                }
                StoreMode::Ephemeral
            }
            Err(KeyringFault::Backend) => return Err(JarStoreError::KeyringError),
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            profile,
            backend,
            mode,
            expected_uid,
            dir_sync: sync_dir,
            _lock: lock,
            revoked: HashSet::new(),
            states: HashMap::new(),
            loaded_or_created: HashSet::new(),
        })
    }

    pub fn mode(&self) -> StoreMode {
        self.mode
    }

    pub fn profile_id(&self) -> ProfileId {
        self.profile
    }

    fn fetch_kek(&self) -> Result<Zeroizing<[u8; KEY_LEN]>, JarStoreError> {
        match self.backend.get_secret(KEK_SERVICE, &self.profile.to_hex()) {
            Ok(Some(secret)) => {
                let kek: [u8; KEY_LEN] = secret
                    .as_slice()
                    .try_into()
                    .map_err(|_| JarStoreError::KeyringError)?;
                Ok(Zeroizing::new(kek))
            }
            Ok(None) => Err(JarStoreError::MissingKey),
            Err(fault) => Err(fault.into()),
        }
    }

    /// A tombstone lookup error other than `NotFound` propagates
    /// (`UnsafePath`): an unreadable tombstone must fail closed,
    /// never read as "not revoked". The tombstone is validated
    /// as evidence before it is trusted — metadata (non-symlink
    /// regular file, expected owner, mode `0600`) and the exact
    /// record naming this profile/partition: an unsafe or
    /// malformed tombstone planted after open makes load/save
    /// fail closed with `UnsafePath` and preserves both it and
    /// the jar, instead of condemning the ciphertext. It is not
    /// cached as revoked, so removing or repairing the unsafe
    /// object restores the deliberate recovery path on the next
    /// attempt/reopen.
    fn is_revoked(&mut self, partition: DurablePartitionId) -> Result<bool, JarStoreError> {
        if self.revoked.contains(&partition) {
            return Ok(true);
        }
        if validate_tombstone_record(&self.dir, self.profile, partition, self.expected_uid)? {
            self.revoked.insert(partition);
            return Ok(true);
        }
        Ok(false)
    }

    /// Load a partition's jar. `Ok(None)` means no jar exists yet
    /// (fresh partition, or ephemeral session). A revoked
    /// partition, an existing jar in ephemeral mode, a missing
    /// KEK, an unknown format, or any authentication failure
    /// refuse and preserve the file byte-for-byte.
    pub fn load(
        &mut self,
        partition: DurablePartitionId,
    ) -> Result<Option<CookieJar>, JarStoreError> {
        validate_existing_dir(&self.dir, self.expected_uid)?;
        if self.is_revoked(partition)? {
            return Err(JarStoreError::Revoked);
        }
        let path = self.dir.join(jar_file_name(partition));
        let Some(bytes) = read_jar_file(&path, self.expected_uid)? else {
            // Jar vanished (or never existed): forget any stale
            // state so a later save cannot resurrect it under the
            // old DEK/generation.
            self.states.remove(&partition);
            self.loaded_or_created.remove(&partition);
            return Ok(None);
        };
        if self.mode == StoreMode::Ephemeral {
            return Err(JarStoreError::KeyringUnavailable);
        }
        let kek = self.fetch_kek()?;
        let decrypted = decrypt_blob(&bytes, self.profile, partition, &kek)?;
        let jar = decode_jar(&decrypted.plaintext)?;
        self.states.insert(
            partition,
            PartitionState {
                dek: decrypted.dek,
                generation: decrypted.generation,
            },
        );
        self.loaded_or_created.insert(partition);
        Ok(Some(jar))
    }

    /// Persist a partition's jar, or report an ephemeral no-op.
    /// Ephemeral mode refuses if a jar file exists; persistent
    /// mode refuses to overwrite a jar this store did not load or
    /// create. A pre-rename write failure preserves the last
    /// valid file and the cached generation; a post-rename
    /// directory-sync failure is `DurabilityUncertain` and the
    /// cached state is reconciled to the landed generation
    /// before it is reported, so retrying is safe.
    pub fn save(
        &mut self,
        partition: DurablePartitionId,
        jar: &CookieJar,
    ) -> Result<SaveOutcome, JarStoreError> {
        validate_existing_dir(&self.dir, self.expected_uid)?;
        if self.is_revoked(partition)? {
            return Err(JarStoreError::Revoked);
        }
        let jar_path = self.dir.join(jar_file_name(partition));
        if self.mode == StoreMode::Ephemeral {
            if file_exists(&jar_path)? {
                return Err(JarStoreError::EphemeralOverwriteRefused);
            }
            return Ok(SaveOutcome::Ephemeral);
        }
        if file_exists(&jar_path)? && !self.loaded_or_created.contains(&partition) {
            return Err(JarStoreError::ExistingJarNotLoaded);
        }
        let plaintext = encode_jar(jar)?;
        let kek = self.fetch_kek()?;
        let (dek, generation) = match self.states.get(&partition) {
            Some(state) => {
                let generation = state
                    .generation
                    .checked_add(1)
                    .ok_or(JarStoreError::WriteFailed)?;
                (Zeroizing::new(*state.dek), generation)
            }
            // First persistent save for this partition: fresh DEK.
            None => (Zeroizing::new(random_bytes::<KEY_LEN>()?), 1),
        };
        let wrap_nonce = random_bytes::<NONCE_LEN>()?;
        let data_nonce = random_bytes::<NONCE_LEN>()?;
        let blob = encrypt_blob(&BlobParams {
            profile: self.profile,
            partition,
            generation,
            kek: &kek,
            dek: &dek,
            wrap_nonce: &wrap_nonce,
            data_nonce: &data_nonce,
            plaintext: &plaintext,
        })?;
        // Re-check revocation immediately before the rename
        // (under the same profile lock): a tombstone that
        // appeared since the save began must win.
        if self.is_revoked(partition)? {
            return Err(JarStoreError::Revoked);
        }
        match atomic_write(
            &self.dir,
            &jar_file_name(partition),
            &blob,
            self.expected_uid,
            self.dir_sync,
        ) {
            Ok(()) => {
                self.states
                    .insert(partition, PartitionState { dek, generation });
                self.loaded_or_created.insert(partition);
                Ok(SaveOutcome::Persisted)
            }
            Err(JarStoreError::DurabilityUncertain) => {
                // The rename landed: the destination already holds
                // this generation in the live filesystem, only its
                // crash durability is in doubt. Reconcile the
                // cached state to the landed file before reporting,
                // so a retry writes generation+1 (and its directory
                // sync also covers this rename) instead of reusing
                // the landed generation or refusing as not-loaded.
                // If a crash reverts the file, the next load
                // reconciles from disk as usual.
                self.states
                    .insert(partition, PartitionState { dek, generation });
                self.loaded_or_created.insert(partition);
                Err(JarStoreError::DurabilityUncertain)
            }
            // Pre-rename failure: destination unchanged, cached
            // previous generation retained for the retry.
            Err(err) => Err(err),
        }
    }

    /// Crash-safe revocation (ADR-0105 B4): in-memory invalidation
    /// first, then a durable tombstone (temp + fsync + rename +
    /// directory fsync), then jar deletion. Success is reported
    /// only after the tombstone is durable; if the tombstone
    /// rename landed but its directory sync failed, the jar is
    /// still deleted and `DurabilityUncertain` is reported.
    /// Jar-deletion failure leaves orphan ciphertext that load still refuses via the
    /// tombstone and that a later open/revoke sweeps. Needs no
    /// keyring access, so logout works with the keyring down.
    pub fn revoke(&mut self, partition: DurablePartitionId) -> Result<(), JarStoreError> {
        let generation = self.next_tombstone_generation(partition);
        // 1. In-memory invalidation first: later saves from this
        // store fail even if the tombstone write fails.
        self.revoked.insert(partition);
        self.states.remove(&partition);
        self.loaded_or_created.remove(&partition);
        // 2. Durable tombstone: only profile_id, partition_id,
        // generation. No secrets.
        let tombstone = tombstone_bytes(self.profile, partition, generation);
        let tombstone_result = atomic_write(
            &self.dir,
            &tombstone_file_name(partition),
            &tombstone,
            self.expected_uid,
            self.dir_sync,
        );
        // 3. Delete the jar (the only wrapped-DEK copy) whenever
        // the tombstone rename landed, including when only its
        // directory sync failed: in-memory state is already
        // revoked and the tombstone is visible, so proceeding is
        // the consistent state; the uncertainty is still reported.
        if matches!(
            tombstone_result,
            Ok(()) | Err(JarStoreError::DurabilityUncertain)
        ) {
            let _ = delete_file(
                &self.dir,
                &jar_file_name(partition),
                self.expected_uid,
                self.dir_sync,
            );
        }
        tombstone_result
    }

    fn next_tombstone_generation(&self, partition: DurablePartitionId) -> u64 {
        if let Some(state) = self.states.get(&partition) {
            return state.generation.saturating_add(1).max(1);
        }
        // Best effort from the (unauthenticated) header: the
        // generation in a tombstone is informational; load
        // refusal never depends on it.
        if let Ok(Some(bytes)) =
            read_jar_file(&self.dir.join(jar_file_name(partition)), self.expected_uid)
        {
            if let Ok(header) = parse_header(&bytes, self.profile, partition) {
                return header.generation.saturating_add(1).max(1);
            }
        }
        1
    }

    /// Delete the profile KEK from the keyring. Refuses while any
    /// jar or tombstone remains: the KEK is deleted last, after
    /// all ciphertext is gone, or it would orphan data.
    pub fn delete_profile_key(&mut self) -> Result<(), JarStoreError> {
        let evidence = sweep_and_scan(&self.dir, self.profile, self.expected_uid)?;
        if evidence.has_jar || evidence.has_tombstone {
            return Err(JarStoreError::ProfileNotEmpty);
        }
        self.backend
            .delete_secret(KEK_SERVICE, &self.profile.to_hex())
            .map_err(JarStoreError::from)
    }

    /// Revoke a partition without opening the store: the
    /// keyring-down logout path. Takes the profile lock, writes
    /// the durable tombstone, and deletes the jar. No keyring
    /// access is needed or attempted.
    pub fn revoke_offline(
        dir: &Path,
        profile: ProfileId,
        partition: DurablePartitionId,
    ) -> Result<(), JarStoreError> {
        Self::revoke_offline_with_expected_uid(dir, profile, partition, effective_uid())
    }

    fn revoke_offline_with_expected_uid(
        dir: &Path,
        profile: ProfileId,
        partition: DurablePartitionId,
        expected_uid: Uid,
    ) -> Result<(), JarStoreError> {
        ensure_dir(dir, expected_uid)?;
        let _lock = acquire_lock(dir, expected_uid)?;
        let _ = sweep_and_scan(dir, profile, expected_uid)?;
        let generation = match read_jar_file(&dir.join(jar_file_name(partition)), expected_uid) {
            Ok(Some(bytes)) => parse_header(&bytes, profile, partition)
                .map(|header| header.generation.saturating_add(1).max(1))
                .unwrap_or(1),
            _ => 1,
        };
        let tombstone = tombstone_bytes(profile, partition, generation);
        let tombstone_result = atomic_write(
            dir,
            &tombstone_file_name(partition),
            &tombstone,
            expected_uid,
            sync_dir,
        );
        if matches!(
            tombstone_result,
            Ok(()) | Err(JarStoreError::DurabilityUncertain)
        ) {
            let _ = delete_file(dir, &jar_file_name(partition), expected_uid, sync_dir);
        }
        tombstone_result
    }
}

#[cfg(target_os = "linux")]
impl EncryptedJarStore<SecretServiceBackend> {
    /// Open with the production Linux Secret Service backend.
    pub fn open_platform(dir: &Path, profile: ProfileId) -> Result<Self, JarStoreError> {
        Self::open(dir, profile, SecretServiceBackend)
    }
}

#[cfg(not(target_os = "linux"))]
impl EncryptedJarStore<UnavailableBackend> {
    /// Non-Linux v1: the keyring crate is not linked at all and
    /// the store is explicitly ephemeral (or refuses, if an
    /// encrypted jar exists).
    pub fn open_platform(dir: &Path, profile: ProfileId) -> Result<Self, JarStoreError> {
        Self::open(dir, profile, UnavailableBackend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RequestContext;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeInner {
        secrets: HashMap<(String, String), Vec<u8>>,
        fault: Option<KeyringFault>,
    }

    /// In-memory keyring fake: test-only, clearly separated from
    /// the production SecretServiceBackend.
    #[derive(Clone, Default)]
    struct FakeBackend {
        inner: Arc<Mutex<FakeInner>>,
    }

    impl FakeBackend {
        fn set_fault(&self, fault: Option<KeyringFault>) {
            self.inner.lock().unwrap().fault = fault;
        }

        fn kek(&self, profile: ProfileId) -> Option<Vec<u8>> {
            self.inner
                .lock()
                .unwrap()
                .secrets
                .get(&(KEK_SERVICE.to_string(), profile.to_hex()))
                .cloned()
        }

        fn remove_kek(&self, profile: ProfileId) {
            self.inner
                .lock()
                .unwrap()
                .secrets
                .remove(&(KEK_SERVICE.to_string(), profile.to_hex()));
        }

        fn insert_raw_kek(&self, profile: ProfileId, secret: Vec<u8>) {
            self.inner
                .lock()
                .unwrap()
                .secrets
                .insert((KEK_SERVICE.to_string(), profile.to_hex()), secret);
        }
    }

    impl KeyringBackend for FakeBackend {
        fn get_secret(
            &self,
            service: &str,
            account: &str,
        ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyringFault> {
            let inner = self.inner.lock().unwrap();
            if let Some(fault) = inner.fault {
                return Err(fault);
            }
            Ok(inner
                .secrets
                .get(&(service.to_string(), account.to_string()))
                .map(|secret| Zeroizing::new(secret.clone())))
        }

        fn set_secret(
            &self,
            service: &str,
            account: &str,
            secret: &[u8],
        ) -> Result<(), KeyringFault> {
            let mut inner = self.inner.lock().unwrap();
            if let Some(fault) = inner.fault {
                return Err(fault);
            }
            inner
                .secrets
                .insert((service.to_string(), account.to_string()), secret.to_vec());
            Ok(())
        }

        fn delete_secret(&self, service: &str, account: &str) -> Result<(), KeyringFault> {
            let mut inner = self.inner.lock().unwrap();
            if let Some(fault) = inner.fault {
                return Err(fault);
            }
            inner
                .secrets
                .remove(&(service.to_string(), account.to_string()));
            Ok(())
        }
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "aib-jar-test-{}-{}",
                std::process::id(),
                to_hex(&random_bytes::<8>().unwrap())
            ));
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn jar_with(value: &str) -> CookieJar {
        let mut jar = CookieJar::new();
        let url = url::Url::parse("https://example.test/dashboard").unwrap();
        assert!(jar.store_set_cookie(
            &url,
            &format!("session={value}; Path=/; Secure; HttpOnly; SameSite=Strict")
        ));
        jar
    }

    fn header_of(jar: &mut CookieJar) -> Option<String> {
        let url = url::Url::parse("https://example.test/dashboard").unwrap();
        jar.cookie_header(&url, RequestContext::TopLevelSameSite)
    }

    /// Known-answer vector for format v1, computed independently
    /// of this crate (Python XChaCha20-Poly1305 verified against
    /// OpenSSL ChaCha20/Poly1305 primitives and the RFC 8439
    /// AEAD vector). Fixed test-only KEK/DEK/nonces.
    #[test]
    fn kat_format_v1_exact_bytes() {
        let profile = ProfileId::from_hex("000102030405060708090a0b0c0d0e0f").unwrap();
        let partition = DurablePartitionId::from_hex("101112131415161718191a1b1c1d1e1f").unwrap();
        let kek: [u8; 32] = std::array::from_fn(|i| 0x20 + i as u8);
        let dek: [u8; 32] = std::array::from_fn(|i| 0x40 + i as u8);
        let wrap_nonce: [u8; 24] = std::array::from_fn(|i| 0x60 + i as u8);
        let data_nonce: [u8; 24] = std::array::from_fn(|i| 0x78 + i as u8);
        let jar = CookieJar {
            cookies: vec![Cookie {
                name: "session".to_string(),
                value: "kat-value".to_string(),
                domain: "example.test".to_string(),
                host_only: true,
                path: "/".to_string(),
                secure: true,
                http_only: true,
                same_site: SameSite::Lax,
                expires_at: None,
                creation_seq: 1,
            }],
            next_seq: 1,
        };
        let plaintext = encode_jar(&jar).unwrap();
        assert_eq!(
            to_hex(&plaintext),
            "01000000000000000100070073657373696f6e09006b61742d76616c75650c006578616d706c652e7465737401002f07010000000000000000000100000000000000"
        );
        let blob = encrypt_blob(&BlobParams {
            profile,
            partition,
            generation: 1,
            kek: &kek,
            dek: &dek,
            wrap_nonce: &wrap_nonce,
            data_nonce: &data_nonce,
            plaintext: &plaintext,
        })
        .unwrap();
        assert_eq!(
            to_hex(&blob),
            "4149424a4152310001010100000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f0100000000000000606162636465666768696a6b6c6d6e6f7071727374757677a8660265c134dd86e248df445eec61d627bdfe463db08f31387b63a166c8dcd83f886779778a00b9f78e3ddda9db843e78797a7b7c7d7e7f808182838485868788898a8b8c8d8e8f52000000da2d55ed04b60ebf565e679685dd99fdea7a964e0954522e23ddeb59024595d067a54a8806d473dd15e81dfd5bb18a684ceb89a69930ae72fda8c06a7463b0118c27c737c6d7f925ccfb21229af62f67910b"
        );
        let decrypted = decrypt_blob(&blob, profile, partition, &kek).unwrap();
        assert_eq!(&*decrypted.plaintext, &*plaintext);
        assert_eq!(&*decrypted.dek, &dek);
        assert_eq!(decrypted.generation, 1);
        let mut decoded = decode_jar(&decrypted.plaintext).unwrap();
        assert_eq!(
            header_of(&mut decoded).as_deref(),
            Some("session=kat-value")
        );
    }

    #[test]
    fn roundtrip_persistent_save_load_restart() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        let mut jar = CookieJar::new();
        let sub = url::Url::parse("https://sub.example.test/").unwrap();
        assert!(jar.store_set_cookie(
            &sub,
            "session=abc; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=3600"
        ));
        assert!(jar.store_set_cookie(&sub, "pref=dark; Domain=example.test; Path=/; Secure"));
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            assert_eq!(store.mode(), StoreMode::Persistent);
            assert!(store.load(partition).unwrap().is_none());
            assert_eq!(store.save(partition, &jar).unwrap(), SaveOutcome::Persisted);
        }
        // Restart: same directory, same keyring.
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        let mut loaded = store.load(partition).unwrap().expect("jar");
        let sub_header = loaded
            .cookie_header(&sub, RequestContext::TopLevelSameSite)
            .unwrap();
        assert!(sub_header.contains("session=abc"), "{sub_header}");
        assert!(sub_header.contains("pref=dark"), "{sub_header}");
        let parent = url::Url::parse("https://example.test/").unwrap();
        let parent_header = loaded
            .cookie_header(&parent, RequestContext::TopLevelSameSite)
            .unwrap();
        assert!(parent_header.contains("pref=dark"), "{parent_header}");
        assert!(!parent_header.contains("session="), "{parent_header}");
        // Unknown partition: nothing, no global fallback.
        let other = DurablePartitionId::mint().unwrap();
        assert!(store.load(other).unwrap().is_none());
    }

    #[test]
    fn fresh_kek_created_once_and_only_in_keyring() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        {
            let _store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
        }
        let kek = fake.kek(profile).expect("KEK created for fresh profile");
        assert_eq!(kek.len(), 32);
        {
            let _store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
        }
        assert_eq!(fake.kek(profile).unwrap(), kek, "KEK not regenerated");
        // The KEK bytes appear in no file in the profile dir.
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(
                !bytes.windows(kek.len()).any(|w| w == kek.as_slice()),
                "KEK leaked to disk"
            );
        }
    }

    #[test]
    fn tamper_rejected_and_file_preserved() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with("tamper-me")).unwrap();
        }
        let jar_path = dir.path().join(jar_file_name(partition));
        let original = std::fs::read(&jar_path).unwrap();
        let cases: &[(usize, JarStoreError)] = &[
            (0, JarStoreError::UnknownFormat),          // magic
            (8, JarStoreError::UnknownFormat),          // version
            (9, JarStoreError::UnknownFormat),          // aead_id
            (10, JarStoreError::UnknownFormat),         // wrap_aead_id
            (11, JarStoreError::UnknownFormat),         // reserved
            (12, JarStoreError::AuthenticationFailed),  // profile id
            (28, JarStoreError::AuthenticationFailed),  // partition id
            (45, JarStoreError::AuthenticationFailed),  // generation (AAD)
            (52, JarStoreError::AuthenticationFailed),  // wrap nonce
            (76, JarStoreError::AuthenticationFailed),  // wrapped DEK
            (123, JarStoreError::AuthenticationFailed), // wrap tag
            (124, JarStoreError::AuthenticationFailed), // data nonce
            (148, JarStoreError::MalformedJar),         // ciphertext_len
            (152, JarStoreError::AuthenticationFailed), // ciphertext
        ];
        for (offset, expected) in cases {
            let mut tampered = original.clone();
            tampered[*offset] ^= 1;
            std::fs::write(&jar_path, &tampered).unwrap();
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            assert_eq!(
                store.load(partition).unwrap_err(),
                *expected,
                "offset {offset}"
            );
            drop(store);
            assert_eq!(
                std::fs::read(&jar_path).unwrap(),
                tampered,
                "file preserved at offset {offset}"
            );
        }
        // Tag tamper (last byte).
        let mut tampered = original.clone();
        *tampered.last_mut().unwrap() ^= 1;
        std::fs::write(&jar_path, &tampered).unwrap();
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        assert_eq!(
            store.load(partition).unwrap_err(),
            JarStoreError::AuthenticationFailed
        );
    }

    #[test]
    fn unknown_version_no_destructive_write() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with("v2-future")).unwrap();
        }
        let jar_path = dir.path().join(jar_file_name(partition));
        let mut bytes = std::fs::read(&jar_path).unwrap();
        bytes[8] = 2; // future format version
        std::fs::write(&jar_path, &bytes).unwrap();
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        assert_eq!(
            store.load(partition).unwrap_err(),
            JarStoreError::UnknownFormat
        );
        // A failed load must not enable a destructive overwrite.
        assert_eq!(
            store.save(partition, &jar_with("overwrite")).unwrap_err(),
            JarStoreError::ExistingJarNotLoaded
        );
        assert_eq!(std::fs::read(&jar_path).unwrap(), bytes);
    }

    #[test]
    fn cross_partition_and_cross_profile_swaps_rejected() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let alice = DurablePartitionId::mint().unwrap();
        let bob = DurablePartitionId::mint().unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(alice, &jar_with("alice-token")).unwrap();
            store.save(bob, &jar_with("bob-token")).unwrap();
        }
        let alice_path = dir.path().join(jar_file_name(alice));
        let bob_path = dir.path().join(jar_file_name(bob));
        let alice_bytes = std::fs::read(&alice_path).unwrap();
        let bob_bytes = std::fs::read(&bob_path).unwrap();
        // Whole-file swap between partitions.
        std::fs::write(&alice_path, &bob_bytes).unwrap();
        std::fs::write(&bob_path, &alice_bytes).unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            assert_eq!(
                store.load(alice).unwrap_err(),
                JarStoreError::AuthenticationFailed
            );
            assert_eq!(
                store.load(bob).unwrap_err(),
                JarStoreError::AuthenticationFailed
            );
        }
        // Wrapped-DEK transplant (wrap nonce + wrapped DEK only).
        std::fs::write(&alice_path, &alice_bytes).unwrap();
        std::fs::write(&bob_path, &bob_bytes).unwrap();
        let mut transplanted = alice_bytes.clone();
        transplanted[52..124].copy_from_slice(&bob_bytes[52..124]);
        std::fs::write(&alice_path, &transplanted).unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            assert_eq!(
                store.load(alice).unwrap_err(),
                JarStoreError::AuthenticationFailed
            );
        }
        // Cross-profile: another profile (different KEK, own dir)
        // must not load this jar under the same partition id.
        std::fs::write(&alice_path, &alice_bytes).unwrap();
        let other_dir = TestDir::new();
        let other_profile = ProfileId::mint().unwrap();
        {
            let mut store =
                EncryptedJarStore::open(other_dir.path(), other_profile, fake.clone()).unwrap();
            store.save(alice, &jar_with("other-profile")).unwrap();
        }
        std::fs::write(other_dir.path().join(jar_file_name(alice)), &alice_bytes).unwrap();
        let mut store = EncryptedJarStore::open(other_dir.path(), other_profile, fake).unwrap();
        assert_eq!(
            store.load(alice).unwrap_err(),
            JarStoreError::AuthenticationFailed
        );
    }

    #[test]
    fn keyring_missing_locked_unavailable_backend() {
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        // Fresh profile, keyring unavailable/locked: explicit
        // ephemeral, saves are reported no-ops, nothing written.
        for fault in [KeyringFault::Unavailable, KeyringFault::Locked] {
            let dir = TestDir::new();
            let fake = FakeBackend::default();
            fake.set_fault(Some(fault));
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
            assert_eq!(store.mode(), StoreMode::Ephemeral);
            assert!(store.load(partition).unwrap().is_none());
            assert_eq!(
                store.save(partition, &jar_with("eph")).unwrap(),
                SaveOutcome::Ephemeral
            );
            assert!(!dir.path().join(jar_file_name(partition)).exists());
        }
        // Fresh profile, backend error: refuse, not ephemeral.
        {
            let dir = TestDir::new();
            let fake = FakeBackend::default();
            fake.set_fault(Some(KeyringFault::Backend));
            assert_eq!(
                EncryptedJarStore::open(dir.path(), profile, fake).unwrap_err(),
                JarStoreError::KeyringError
            );
        }
        // Malformed (wrong-length) KEK: refuse.
        {
            let dir = TestDir::new();
            let fake = FakeBackend::default();
            fake.insert_raw_kek(profile, vec![7u8; 16]);
            assert_eq!(
                EncryptedJarStore::open(dir.path(), profile, fake).unwrap_err(),
                JarStoreError::KeyringError
            );
        }
        // Existing jar: unavailable/locked/backend all refuse at
        // open; the jar is preserved.
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with("keep-me")).unwrap();
        }
        let jar_path = dir.path().join(jar_file_name(partition));
        let original = std::fs::read(&jar_path).unwrap();
        for (fault, expected) in [
            (KeyringFault::Unavailable, JarStoreError::KeyringUnavailable),
            (KeyringFault::Locked, JarStoreError::KeyringLocked),
            (KeyringFault::Backend, JarStoreError::KeyringError),
        ] {
            fake.set_fault(Some(fault));
            assert_eq!(
                EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap_err(),
                expected
            );
            assert_eq!(std::fs::read(&jar_path).unwrap(), original);
        }
        fake.set_fault(None);
        // Existing jar, KEK deleted: MissingKey, no regeneration.
        fake.remove_kek(profile);
        assert_eq!(
            EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap_err(),
            JarStoreError::MissingKey
        );
        assert!(fake.kek(profile).is_none(), "KEK must not be regenerated");
        assert_eq!(std::fs::read(&jar_path).unwrap(), original);
    }

    #[test]
    fn ephemeral_never_overwrites_existing_jar() {
        // A valid jar from another profile appears in an ephemeral
        // store's directory (e.g. keyring went down, or the jar
        // became visible later in the session).
        let foreign_dir = TestDir::new();
        let foreign_fake = FakeBackend::default();
        let foreign_profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        {
            let mut store =
                EncryptedJarStore::open(foreign_dir.path(), foreign_profile, foreign_fake).unwrap();
            store.save(partition, &jar_with("foreign")).unwrap();
        }
        let foreign_bytes =
            std::fs::read(foreign_dir.path().join(jar_file_name(partition))).unwrap();

        let dir = TestDir::new();
        let fake = FakeBackend::default();
        fake.set_fault(Some(KeyringFault::Unavailable));
        let profile = ProfileId::mint().unwrap();
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        assert_eq!(store.mode(), StoreMode::Ephemeral);
        assert_eq!(
            store.save(partition, &jar_with("eph")).unwrap(),
            SaveOutcome::Ephemeral
        );
        // Jar appears after the ephemeral session started.
        let jar_path = dir.path().join(jar_file_name(partition));
        std::fs::write(&jar_path, &foreign_bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&jar_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(
            store.save(partition, &jar_with("clobber")).unwrap_err(),
            JarStoreError::EphemeralOverwriteRefused
        );
        assert_eq!(
            store.load(partition).unwrap_err(),
            JarStoreError::KeyringUnavailable
        );
        assert_eq!(std::fs::read(&jar_path).unwrap(), foreign_bytes);
    }

    #[test]
    fn truncated_malformed_oversized_rejected() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with("truncate-me")).unwrap();
        }
        let jar_path = dir.path().join(jar_file_name(partition));
        let original = std::fs::read(&jar_path).unwrap();
        let mut appended = original.clone();
        appended.push(0);
        let cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            original[..100].to_vec(),
            original[..original.len() - 1].to_vec(),
            appended,
            vec![0u8; (MAX_FILE_BYTES + 1) as usize],
        ];
        for case in cases {
            std::fs::write(&jar_path, &case).unwrap();
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            assert_eq!(
                store.load(partition).unwrap_err(),
                JarStoreError::MalformedJar,
                "len {}",
                case.len()
            );
            drop(store);
            assert_eq!(std::fs::read(&jar_path).unwrap(), case, "preserved");
        }
    }

    #[test]
    fn revocation_restart_stale_write_and_interrupted_deletion() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        let jar_path = dir.path().join(jar_file_name(partition));
        let tombstone_path = dir.path().join(tombstone_file_name(partition));
        let saved_bytes;
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with("logout-me")).unwrap();
            saved_bytes = std::fs::read(&jar_path).unwrap();
            store.revoke(partition).unwrap();
            assert!(!jar_path.exists(), "jar deleted");
            assert!(tombstone_path.exists(), "tombstone durable");
            // Stale write / load from the same store fail.
            assert_eq!(
                store.save(partition, &jar_with("zombie")).unwrap_err(),
                JarStoreError::Revoked
            );
            assert_eq!(store.load(partition).unwrap_err(), JarStoreError::Revoked);
        }
        // Restart: still revoked.
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            assert_eq!(store.load(partition).unwrap_err(), JarStoreError::Revoked);
            assert_eq!(
                store.save(partition, &jar_with("zombie")).unwrap_err(),
                JarStoreError::Revoked
            );
        }
        // Interrupted deletion: jar file reappears next to the
        // tombstone. Load still refuses; open sweeps the orphan.
        std::fs::write(&jar_path, &saved_bytes).unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
            assert!(!jar_path.exists(), "orphan ciphertext swept on open");
            assert_eq!(store.load(partition).unwrap_err(), JarStoreError::Revoked);
        }
    }

    #[test]
    fn revocation_with_keyring_down() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with("logout-down")).unwrap();
            // Keyring goes down mid-session: revoke needs no key.
            fake.set_fault(Some(KeyringFault::Unavailable));
            store.revoke(partition).unwrap();
            assert_eq!(store.load(partition).unwrap_err(), JarStoreError::Revoked);
        }
        // Offline logout path: jar exists, keyring down, store
        // cannot even open — revocation still succeeds.
        fake.set_fault(None);
        let partition2 = DurablePartitionId::mint().unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition2, &jar_with("offline")).unwrap();
        }
        fake.set_fault(Some(KeyringFault::Locked));
        assert!(EncryptedJarStore::open(dir.path(), profile, fake.clone()).is_err());
        EncryptedJarStore::<FakeBackend>::revoke_offline(dir.path(), profile, partition2).unwrap();
        assert!(!dir.path().join(jar_file_name(partition2)).exists());
        assert!(dir.path().join(tombstone_file_name(partition2)).exists());
        fake.set_fault(None);
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        assert_eq!(store.load(partition2).unwrap_err(), JarStoreError::Revoked);
    }

    #[test]
    fn interrupted_write_stray_temp_swept_jar_intact() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with("survivor")).unwrap();
        }
        // Simulate a crashed write: stray temp next to valid jar.
        let temp_path = dir
            .path()
            .join(format!("{}.tmp-0123456789abcdef", partition.to_hex()));
        std::fs::write(&temp_path, b"partial garbage").unwrap();
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        assert!(!temp_path.exists(), "stray temp swept");
        let mut loaded = store.load(partition).unwrap().expect("jar intact");
        assert_eq!(header_of(&mut loaded).as_deref(), Some("session=survivor"));
    }

    #[test]
    fn oversized_plaintext_write_failed_preserves_last_valid() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        store.save(partition, &jar_with("good")).unwrap();
        let jar_path = dir.path().join(jar_file_name(partition));
        let original = std::fs::read(&jar_path).unwrap();
        // 256 cookies at the field caps encode past 4 MiB.
        let big = CookieJar {
            cookies: (0..MAX_COOKIES)
                .map(|i| Cookie {
                    name: format!("n{i}"),
                    value: "v".repeat(4000),
                    domain: format!("{}.test", "a".repeat(8000)),
                    host_only: true,
                    path: format!("/{}", "p".repeat(8000)),
                    secure: true,
                    http_only: true,
                    same_site: SameSite::Lax,
                    expires_at: None,
                    creation_seq: (i + 1) as u64,
                })
                .collect(),
            next_seq: MAX_COOKIES as u64,
        };
        assert_eq!(
            store.save(partition, &big).unwrap_err(),
            JarStoreError::WriteFailed
        );
        assert_eq!(std::fs::read(&jar_path).unwrap(), original);
        let mut loaded = store.load(partition).unwrap().expect("last valid jar");
        assert_eq!(header_of(&mut loaded).as_deref(), Some("session=good"));
    }

    #[test]
    fn no_plaintext_in_files_debug_or_errors() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        store
            .save(partition, &jar_with("super-secret-value-12345"))
            .unwrap();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let path = entry.unwrap().path();
            let bytes = std::fs::read(&path).unwrap();
            for needle in [
                &b"super-secret-value-12345"[..],
                b"example.test",
                b"session",
            ] {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle),
                    "plaintext {needle:?} in {path:?}"
                );
            }
        }
        let debug = format!("{store:?}");
        assert!(!debug.contains("super-secret"), "{debug}");
        let err = JarStoreError::AuthenticationFailed.to_string();
        assert!(!err.contains("super-secret"), "{err}");
    }

    #[test]
    fn generation_increments_fresh_nonces_each_save() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        let jar_path = dir.path().join(jar_file_name(partition));
        let generation_of = |bytes: &[u8]| u64::from_le_bytes(bytes[44..52].try_into().unwrap());
        let first;
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with("one")).unwrap();
            first = std::fs::read(&jar_path).unwrap();
            assert_eq!(generation_of(&first), 1);
            store.save(partition, &jar_with("two")).unwrap();
            let second = std::fs::read(&jar_path).unwrap();
            assert_eq!(generation_of(&second), 2);
            assert_ne!(first[52..76], second[52..76], "fresh wrap nonce");
            assert_ne!(first[124..148], second[124..148], "fresh data nonce");
            assert_ne!(first[76..124], second[76..124], "fresh wrap");
        }
        // Restart + load + save continues the generation.
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        let loaded = store.load(partition).unwrap().expect("jar");
        store.save(partition, &loaded).unwrap();
        assert_eq!(generation_of(&std::fs::read(&jar_path).unwrap()), 3);
    }

    #[test]
    fn save_without_load_refuses_existing_jar() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with("first")).unwrap();
        }
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        assert_eq!(
            store.save(partition, &jar_with("clobber")).unwrap_err(),
            JarStoreError::ExistingJarNotLoaded
        );
        let mut loaded = store.load(partition).unwrap().expect("jar");
        assert_eq!(header_of(&mut loaded).as_deref(), Some("session=first"));
        assert_eq!(
            store.save(partition, &jar_with("second")).unwrap(),
            SaveOutcome::Persisted
        );
    }

    #[test]
    fn profile_lock_is_exclusive() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
        assert_eq!(
            EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap_err(),
            JarStoreError::Locked
        );
        drop(store);
        let _store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
    }

    #[test]
    fn delete_profile_key_requires_empty_profile() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
        store.save(partition, &jar_with("x")).unwrap();
        assert_eq!(
            store.delete_profile_key().unwrap_err(),
            JarStoreError::ProfileNotEmpty
        );
        store.revoke(partition).unwrap();
        // Tombstone remains: KEK still cannot be deleted.
        assert_eq!(
            store.delete_profile_key().unwrap_err(),
            JarStoreError::ProfileNotEmpty
        );
        drop(store);
        // Fresh profile with no jars/tombstones: deletion works.
        let dir2 = TestDir::new();
        let profile2 = ProfileId::mint().unwrap();
        let mut store2 = EncryptedJarStore::open(dir2.path(), profile2, fake.clone()).unwrap();
        assert!(fake.kek(profile2).is_some());
        store2.delete_profile_key().unwrap();
        assert!(fake.kek(profile2).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_dir_and_file_refused() {
        use std::os::unix::fs::PermissionsExt;
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        // Directory with wrong mode: refuse, never chmod.
        {
            let dir = TestDir::new();
            std::fs::create_dir(dir.path()).unwrap();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            let fake = FakeBackend::default();
            assert_eq!(
                EncryptedJarStore::open(dir.path(), profile, fake).unwrap_err(),
                JarStoreError::UnsafePath
            );
            let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "foreign directory not chmodded");
        }
        // Symlinked directory: refuse.
        {
            let real = TestDir::new();
            std::fs::create_dir(real.path()).unwrap();
            std::fs::set_permissions(real.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            let link = TestDir::new();
            std::os::unix::fs::symlink(real.path(), link.path()).unwrap();
            let fake = FakeBackend::default();
            assert_eq!(
                EncryptedJarStore::open(link.path(), profile, fake).unwrap_err(),
                JarStoreError::UnsafePath
            );
        }
        // Jar file with wrong mode: refuse load.
        {
            let dir = TestDir::new();
            let fake = FakeBackend::default();
            {
                let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
                store.save(partition, &jar_with("mode")).unwrap();
            }
            let jar_path = dir.path().join(jar_file_name(partition));
            std::fs::set_permissions(&jar_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            assert_eq!(
                store.load(partition).unwrap_err(),
                JarStoreError::UnsafePath
            );
            drop(store);
            // Symlinked jar file: refuse load.
            let target = dir.path().join("elsewhere.bin");
            std::fs::rename(&jar_path, &target).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::os::unix::fs::symlink(&target, &jar_path).unwrap();
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
            assert_eq!(
                store.load(partition).unwrap_err(),
                JarStoreError::UnsafePath
            );
        }
    }

    thread_local! {
        /// Arms the next injected directory sync to fail once.
        static FAIL_NEXT_DIR_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn fail_next_dir_sync(_dir: &Path) -> Result<(), JarStoreError> {
        FAIL_NEXT_DIR_SYNC.with(|flag| {
            if flag.replace(false) {
                Err(JarStoreError::WriteFailed)
            } else {
                Ok(())
            }
        })
    }

    fn arm_dir_sync_failure() {
        FAIL_NEXT_DIR_SYNC.with(|flag| flag.set(true));
    }

    #[test]
    fn atomic_write_distinguishes_pre_and_post_rename_failure() {
        let dir = TestDir::new();
        ensure_dir(dir.path(), effective_uid()).unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        let final_name = jar_file_name(partition);
        // Pre-rename refusal: an existing non-regular destination
        // (a directory) is refused before replacement, untouched,
        // and no temp is left behind.
        std::fs::create_dir(dir.path().join(&final_name)).unwrap();
        assert_eq!(
            atomic_write(
                dir.path(),
                &final_name,
                b"ciphertext",
                effective_uid(),
                sync_dir
            )
            .unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert!(dir.path().join(&final_name).is_dir(), "destination intact");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "temp removed after pre-rename failure"
        );
        std::fs::remove_dir(dir.path().join(&final_name)).unwrap();
        // Post-rename failure: directory sync fails after the
        // rename landed; the new bytes are already the
        // destination and the error says so.
        fn always_fail_sync(_dir: &Path) -> Result<(), JarStoreError> {
            Err(JarStoreError::WriteFailed)
        }
        assert_eq!(
            atomic_write(
                dir.path(),
                &final_name,
                b"ciphertext",
                effective_uid(),
                always_fail_sync
            )
            .unwrap_err(),
            JarStoreError::DurabilityUncertain
        );
        assert_eq!(
            std::fs::read(dir.path().join(&final_name)).unwrap(),
            b"ciphertext",
            "destination already replaced"
        );
    }

    #[test]
    fn post_rename_sync_failure_reconciles_cached_state() {
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        let jar_path = dir.path().join(jar_file_name(partition));
        let generation_of = |bytes: &[u8]| u64::from_le_bytes(bytes[44..52].try_into().unwrap());
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        store.dir_sync = fail_next_dir_sync;
        store.save(partition, &jar_with("one")).unwrap();
        assert_eq!(generation_of(&std::fs::read(&jar_path).unwrap()), 1);
        // Fault-inject exactly at the post-rename directory sync.
        arm_dir_sync_failure();
        assert_eq!(
            store.save(partition, &jar_with("two")).unwrap_err(),
            JarStoreError::DurabilityUncertain
        );
        // The destination already holds generation 2...
        assert_eq!(generation_of(&std::fs::read(&jar_path).unwrap()), 2);
        // ...and the cached state was reconciled to it: a retry
        // without reloading writes generation 3, never reusing
        // the landed generation 2.
        assert_eq!(
            store.save(partition, &jar_with("three")).unwrap(),
            SaveOutcome::Persisted
        );
        assert_eq!(generation_of(&std::fs::read(&jar_path).unwrap()), 3);
        let mut loaded = store.load(partition).unwrap().expect("jar");
        assert_eq!(header_of(&mut loaded).as_deref(), Some("session=three"));
        // First save landing uncertainly: retry must not refuse
        // as not-loaded nor restart at generation 1 over the
        // landed file.
        let fresh = DurablePartitionId::mint().unwrap();
        let fresh_path = dir.path().join(jar_file_name(fresh));
        arm_dir_sync_failure();
        assert_eq!(
            store.save(fresh, &jar_with("fresh-one")).unwrap_err(),
            JarStoreError::DurabilityUncertain
        );
        assert_eq!(generation_of(&std::fs::read(&fresh_path).unwrap()), 1);
        assert_eq!(
            store.save(fresh, &jar_with("fresh-two")).unwrap(),
            SaveOutcome::Persisted
        );
        assert_eq!(generation_of(&std::fs::read(&fresh_path).unwrap()), 2);
        // Revocation whose tombstone sync fails: uncertainty is
        // reported, but the jar is still deleted and the
        // partition stays revoked in memory.
        let doomed = DurablePartitionId::mint().unwrap();
        store.save(doomed, &jar_with("doomed")).unwrap();
        arm_dir_sync_failure();
        assert_eq!(
            store.revoke(doomed).unwrap_err(),
            JarStoreError::DurabilityUncertain
        );
        assert!(!dir.path().join(jar_file_name(doomed)).exists());
        assert!(dir.path().join(tombstone_file_name(doomed)).exists());
        assert_eq!(
            store.save(doomed, &jar_with("zombie")).unwrap_err(),
            JarStoreError::Revoked
        );
    }

    #[cfg(unix)]
    #[test]
    fn ownership_mismatch_refused_before_read_write_cleanup() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        let jar_path = dir.path().join(jar_file_name(partition));
        let tombstone_path = dir.path().join(tombstone_file_name(partition));
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with("owned")).unwrap();
        }
        let original = std::fs::read(&jar_path).unwrap();
        // A stray temp that a correct open would sweep.
        let temp_path = dir
            .path()
            .join(format!("{}.tmp-0123456789abcdef", partition.to_hex()));
        std::fs::write(&temp_path, b"stray").unwrap();
        std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        // Injectable expected UID that is not the owner.
        let wrong_uid = effective_uid().wrapping_add(1);
        assert_ne!(wrong_uid, effective_uid());
        // Open refuses before lock/sweep: nothing cleaned up,
        // jar byte-identical.
        assert_eq!(
            EncryptedJarStore::open_with_expected_uid(dir.path(), profile, fake.clone(), wrong_uid)
                .unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert!(temp_path.exists(), "no cleanup under wrong owner");
        assert_eq!(std::fs::read(&jar_path).unwrap(), original);
        // Each opened object refuses individually: directory,
        // lock file, jar file, offline revocation.
        assert_eq!(
            validate_existing_dir(dir.path(), wrong_uid).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(
            acquire_lock(dir.path(), wrong_uid).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(
            read_jar_file(&jar_path, wrong_uid).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(
            EncryptedJarStore::<FakeBackend>::revoke_offline_with_expected_uid(
                dir.path(),
                profile,
                partition,
                wrong_uid
            )
            .unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(std::fs::read(&jar_path).unwrap(), original);
        assert!(!tombstone_path.exists(), "no tombstone written");
        // Correct owner: open sweeps the temp, load works.
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        assert!(!temp_path.exists(), "temp swept under correct owner");
        // Mid-session mismatch: load/save refuse, jar untouched.
        store.expected_uid = wrong_uid;
        assert_eq!(
            store.load(partition).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(
            store.save(partition, &jar_with("clobber")).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(std::fs::read(&jar_path).unwrap(), original);
        store.expected_uid = effective_uid();
        let mut loaded = store.load(partition).unwrap().expect("jar");
        assert_eq!(header_of(&mut loaded).as_deref(), Some("session=owned"));
        // Revoke under mismatch: no tombstone, jar preserved, and
        // in-memory revocation still fails closed afterwards.
        store.expected_uid = wrong_uid;
        assert_eq!(
            store.revoke(partition).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(std::fs::read(&jar_path).unwrap(), original);
        assert!(!tombstone_path.exists());
        store.expected_uid = effective_uid();
        assert_eq!(
            store.save(partition, &jar_with("zombie")).unwrap_err(),
            JarStoreError::Revoked
        );
    }

    /// Write-side destination discipline: with a valid (0700,
    /// correctly owned) directory, a jar/tombstone destination
    /// that is wrong-mode, symlinked, or wrong-owner is refused
    /// before replacement and preserved byte-for-byte; fixing
    /// the mode lets the same save/revoke succeed.
    #[cfg(unix)]
    #[test]
    fn write_refuses_wrong_mode_or_owner_destination_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let partition = DurablePartitionId::mint().unwrap();
        let jar_path = dir.path().join(jar_file_name(partition));
        let mode_of_path = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        let no_temps = |dir: &Path| {
            std::fs::read_dir(dir).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-")
            })
        };
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        store.save(partition, &jar_with("owned")).unwrap();
        let original = std::fs::read(&jar_path).unwrap();
        // Wrong-owner destination check in isolation (the
        // directory itself is valid and correctly owned; a
        // second user is unavailable, so the injectable UID
        // exercises the owner branch of the destination check).
        let wrong_uid = effective_uid().wrapping_add(1);
        assert_eq!(
            validate_existing_destination(&jar_path, wrong_uid).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(
            validate_existing_destination(&dir.path().join("absent.jar"), wrong_uid),
            Ok(()),
            "absent destination is a first write"
        );
        // Wrong-mode jar destination: save refuses, jar and its
        // mode are preserved, no temp is left.
        std::fs::set_permissions(&jar_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            store.save(partition, &jar_with("clobber")).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(std::fs::read(&jar_path).unwrap(), original);
        assert_eq!(mode_of_path(&jar_path), 0o644);
        assert!(no_temps(dir.path()));
        // Symlinked jar destination: save refuses and neither
        // the link nor its target is replaced.
        std::fs::set_permissions(&jar_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let target = dir.path().join("elsewhere.bin");
        std::fs::rename(&jar_path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &jar_path).unwrap();
        assert_eq!(
            store.save(partition, &jar_with("clobber")).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert!(std::fs::symlink_metadata(&jar_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), original);
        assert!(no_temps(dir.path()));
        std::fs::remove_file(&jar_path).unwrap();
        std::fs::rename(&target, &jar_path).unwrap();
        // Restored valid destination: the retry succeeds and
        // writes the next generation exactly once (the refused
        // saves consumed none).
        store.save(partition, &jar_with("retry")).unwrap();
        let generation = u64::from_le_bytes(
            std::fs::read(&jar_path).unwrap()[44..52]
                .try_into()
                .unwrap(),
        );
        assert_eq!(generation, 2);
        // Wrong-mode tombstone destination: revoke refuses,
        // both the planted tombstone and the jar are preserved.
        let tombstone_path = dir.path().join(tombstone_file_name(partition));
        std::fs::write(&tombstone_path, b"planted").unwrap();
        std::fs::set_permissions(&tombstone_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let jar_before = std::fs::read(&jar_path).unwrap();
        assert_eq!(
            store.revoke(partition).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(std::fs::read(&tombstone_path).unwrap(), b"planted");
        assert_eq!(mode_of_path(&tombstone_path), 0o644);
        assert_eq!(std::fs::read(&jar_path).unwrap(), jar_before);
        assert!(no_temps(dir.path()));
        // Valid tombstone destination again: revoke lands and
        // the jar is deleted.
        std::fs::set_permissions(&tombstone_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        store.revoke(partition).unwrap();
        assert!(!jar_path.exists());
        assert_ne!(std::fs::read(&tombstone_path).unwrap(), b"planted");
    }

    /// Startup sweep must not delete ciphertext on a matching
    /// `.revoked` name alone: an unsafe tombstone (wrong mode,
    /// symlink, non-regular type; wrong owner via the shared
    /// validator) preserves both objects across reopen and makes
    /// load/save fail closed. Only a validated tombstone sweeps
    /// the orphan jar; removing an unsafe tombstone recovers the
    /// intact jar on reopen.
    #[cfg(unix)]
    #[test]
    fn unsafe_tombstone_preserves_jar_across_reopen() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new();
        let fake = FakeBackend::default();
        let profile = ProfileId::mint().unwrap();
        let mode_of_path = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        let save_jar = |partition: DurablePartitionId, value: &str| -> Vec<u8> {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            store.save(partition, &jar_with(value)).unwrap();
            std::fs::read(dir.path().join(jar_file_name(partition))).unwrap()
        };
        let reopen_err = |fake: &FakeBackend| {
            EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap_err()
        };

        // Wrong-mode tombstone planted after open: load/save fail
        // closed with UnsafePath, both objects preserved.
        let partition = DurablePartitionId::mint().unwrap();
        let jar_path = dir.path().join(jar_file_name(partition));
        let tombstone_path = dir.path().join(tombstone_file_name(partition));
        let original = save_jar(partition, "keep-me");
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            std::fs::write(&tombstone_path, b"planted").unwrap();
            std::fs::set_permissions(&tombstone_path, std::fs::Permissions::from_mode(0o644))
                .unwrap();
            assert_eq!(
                store.load(partition).unwrap_err(),
                JarStoreError::UnsafePath
            );
            assert_eq!(
                store.save(partition, &jar_with("clobber")).unwrap_err(),
                JarStoreError::UnsafePath
            );
            assert_eq!(std::fs::read(&jar_path).unwrap(), original);
            assert_eq!(std::fs::read(&tombstone_path).unwrap(), b"planted");
        }
        // Reopen: sweep refuses before deleting anything — jar,
        // tombstone, and even a stray temp all survive.
        let temp_path = dir
            .path()
            .join(format!("{}.tmp-0123456789abcdef", partition.to_hex()));
        std::fs::write(&temp_path, b"stray").unwrap();
        assert_eq!(reopen_err(&fake), JarStoreError::UnsafePath);
        assert_eq!(std::fs::read(&jar_path).unwrap(), original);
        assert_eq!(std::fs::read(&tombstone_path).unwrap(), b"planted");
        assert_eq!(mode_of_path(&tombstone_path), 0o644);
        assert!(temp_path.exists(), "nothing swept past unsafe tombstone");
        // Owner branch of the same validator the sweep and
        // is_revoked call (a second user is unavailable, so the
        // injectable UID exercises it): with the mode repaired, a
        // wrong owner still refuses, the correct owner validates.
        std::fs::set_permissions(&tombstone_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let wrong_uid = effective_uid().wrapping_add(1);
        assert_eq!(
            validate_existing_regular_file(&tombstone_path, wrong_uid).unwrap_err(),
            JarStoreError::UnsafePath
        );
        assert_eq!(
            validate_existing_regular_file(&tombstone_path, effective_uid()),
            Ok(true)
        );
        assert_eq!(std::fs::read(&jar_path).unwrap(), original);
        // The repaired-metadata body is still not a tombstone
        // record ("planted"): reopen must refuse and preserve
        // jar, marker, and temp — metadata alone never condemns
        // ciphertext.
        assert_eq!(reopen_err(&fake), JarStoreError::UnsafePath);
        assert_eq!(std::fs::read(&jar_path).unwrap(), original);
        assert_eq!(std::fs::read(&tombstone_path).unwrap(), b"planted");
        assert!(temp_path.exists(), "nothing swept past malformed tombstone");
        // A real tombstone record for this profile/partition:
        // reopen sweeps the orphan jar and the stray temp, and
        // load refuses as revoked.
        std::fs::write(&tombstone_path, tombstone_bytes(profile, partition, 2)).unwrap();
        std::fs::set_permissions(&tombstone_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            assert!(!jar_path.exists(), "validated tombstone sweeps orphan");
            assert!(!temp_path.exists(), "stray temp swept");
            assert!(tombstone_path.exists());
            assert_eq!(store.load(partition).unwrap_err(), JarStoreError::Revoked);
            assert_eq!(
                store.save(partition, &jar_with("zombie")).unwrap_err(),
                JarStoreError::Revoked
            );
        }

        // Malformed/mismatched records with ordinary metadata:
        // wrong length, another profile, another partition, and
        // zero generation each preserve the jar across reopen
        // and fail closed; removing the marker recovers the jar.
        let other_profile = ProfileId::mint().unwrap();
        let other_partition = DurablePartitionId::mint().unwrap();
        for label in [
            "short",
            "long",
            "wrong-profile",
            "wrong-partition",
            "zero-generation",
        ] {
            let part = DurablePartitionId::mint().unwrap();
            let body: Vec<u8> = match label {
                "short" => b"planted".to_vec(),
                "long" => vec![0u8; TOMBSTONE_LEN + 1],
                "wrong-profile" => tombstone_bytes(other_profile, part, 1).to_vec(),
                "wrong-partition" => tombstone_bytes(profile, other_partition, 1).to_vec(),
                _ => tombstone_bytes(profile, part, 0).to_vec(),
            };
            let jar_p = dir.path().join(jar_file_name(part));
            let tomb_p = dir.path().join(tombstone_file_name(part));
            let orig = save_jar(part, label);
            std::fs::write(&tomb_p, &body).unwrap();
            std::fs::set_permissions(&tomb_p, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(reopen_err(&fake), JarStoreError::UnsafePath, "{label}");
            assert_eq!(std::fs::read(&jar_p).unwrap(), orig, "{label}");
            assert_eq!(std::fs::read(&tomb_p).unwrap(), body, "{label}");
            std::fs::remove_file(&tomb_p).unwrap();
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            let mut loaded = store.load(part).unwrap().expect("jar recovered");
            assert_eq!(
                header_of(&mut loaded).as_deref(),
                Some(format!("session={label}").as_str()),
                "{label}"
            );
        }

        // Malformed record planted after open (valid metadata):
        // load/save fail closed with UnsafePath, not Revoked,
        // and both objects are preserved.
        let partition_m = DurablePartitionId::mint().unwrap();
        let jar_m_path = dir.path().join(jar_file_name(partition_m));
        let tomb_m_path = dir.path().join(tombstone_file_name(partition_m));
        let original_m = save_jar(partition_m, "malformed-keep");
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            std::fs::write(&tomb_m_path, b"planted").unwrap();
            std::fs::set_permissions(&tomb_m_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                store.load(partition_m).unwrap_err(),
                JarStoreError::UnsafePath
            );
            assert_eq!(
                store.save(partition_m, &jar_with("clobber")).unwrap_err(),
                JarStoreError::UnsafePath
            );
            assert_eq!(std::fs::read(&jar_m_path).unwrap(), original_m);
            assert_eq!(std::fs::read(&tomb_m_path).unwrap(), b"planted");
        }
        std::fs::remove_file(&tomb_m_path).unwrap();

        // Symlinked tombstone: reopen refuses, jar, link, and
        // link target preserved; removing the link recovers.
        let partition2 = DurablePartitionId::mint().unwrap();
        let jar2_path = dir.path().join(jar_file_name(partition2));
        let tombstone2_path = dir.path().join(tombstone_file_name(partition2));
        let original2 = save_jar(partition2, "link-keep");
        let target = dir.path().join("elsewhere.bin");
        std::fs::write(&target, b"target").unwrap();
        std::os::unix::fs::symlink(&target, &tombstone2_path).unwrap();
        assert_eq!(reopen_err(&fake), JarStoreError::UnsafePath);
        assert_eq!(std::fs::read(&jar2_path).unwrap(), original2);
        assert!(std::fs::symlink_metadata(&tombstone2_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"target");
        std::fs::remove_file(&tombstone2_path).unwrap();
        {
            let mut store = EncryptedJarStore::open(dir.path(), profile, fake.clone()).unwrap();
            let mut loaded = store.load(partition2).unwrap().expect("jar recovered");
            assert_eq!(header_of(&mut loaded).as_deref(), Some("session=link-keep"));
        }

        // Non-regular tombstone (directory): reopen refuses, jar
        // and directory preserved; removing it recovers.
        let partition3 = DurablePartitionId::mint().unwrap();
        let jar3_path = dir.path().join(jar_file_name(partition3));
        let tombstone3_path = dir.path().join(tombstone_file_name(partition3));
        let original3 = save_jar(partition3, "dir-keep");
        std::fs::create_dir(&tombstone3_path).unwrap();
        assert_eq!(reopen_err(&fake), JarStoreError::UnsafePath);
        assert_eq!(std::fs::read(&jar3_path).unwrap(), original3);
        assert!(tombstone3_path.is_dir());
        std::fs::remove_dir(&tombstone3_path).unwrap();
        let mut store = EncryptedJarStore::open(dir.path(), profile, fake).unwrap();
        let mut loaded = store.load(partition3).unwrap().expect("jar recovered");
        assert_eq!(header_of(&mut loaded).as_deref(), Some("session=dir-keep"));
    }

    #[test]
    fn durable_id_hex_is_strict() {
        let id = DurablePartitionId::mint().unwrap();
        assert_eq!(DurablePartitionId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(id.to_hex().len(), 32);
        for bad in [
            "",
            "abc",
            "000102030405060708090A0B0C0D0E0F",   // uppercase
            "000102030405060708090a0b0c0d0e0",    // short
            "000102030405060708090a0b0c0d0e0f00", // long
            "zz0102030405060708090a0b0c0d0e0f",   // non-hex
            "../0102030405060708090a0b0c0d0e0",   // traversal-ish
        ] {
            assert_eq!(DurablePartitionId::from_hex(bad), None, "{bad}");
            assert_eq!(ProfileId::from_hex(bad), None, "{bad}");
        }
        assert_ne!(
            DurablePartitionId::mint().unwrap(),
            DurablePartitionId::mint().unwrap()
        );
    }

    #[test]
    fn decode_bounds_checked() {
        assert_eq!(decode_jar(&[]).unwrap_err(), JarStoreError::MalformedJar);
        // Count above MAX_COOKIES.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&1u64.to_le_bytes());
        bytes.extend_from_slice(&((MAX_COOKIES + 1) as u16).to_le_bytes());
        assert_eq!(decode_jar(&bytes).unwrap_err(), JarStoreError::MalformedJar);
        // Trailing bytes after a valid encoding.
        let encoded = encode_jar(&jar_with("x")).unwrap();
        let mut trailing = encoded.to_vec();
        trailing.push(0);
        assert_eq!(
            decode_jar(&trailing).unwrap_err(),
            JarStoreError::MalformedJar
        );
        // Truncated field.
        assert_eq!(
            decode_jar(&encoded[..encoded.len() / 2]).unwrap_err(),
            JarStoreError::MalformedJar
        );
        // Field length beyond remaining input / cap.
        let mut bogus = Vec::new();
        bogus.extend_from_slice(&1u64.to_le_bytes());
        bogus.extend_from_slice(&1u16.to_le_bytes());
        bogus.extend_from_slice(&u16::MAX.to_le_bytes());
        bogus.extend_from_slice(b"short");
        assert_eq!(decode_jar(&bogus).unwrap_err(), JarStoreError::MalformedJar);
    }
}
