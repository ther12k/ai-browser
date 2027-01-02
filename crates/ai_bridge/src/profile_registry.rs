//! Durable, shell-owned default-profile handle and revision registry (ADR-0125 slice 5).
//!
//! This module stores only the opaque `RestorePartitionHandle` bytes and a nonzero
//! revision. Its strict fixed-width binary record is versioned and checksummed;
//! it rejects unknown versions and malformed state rather than resetting it. The
//! checksum detects accidental corruption/truncation, not same-uid tampering:
//! envelope AEAD and owner custody remain the authority boundary. The registry
//! does not provision custody keys, restore at startup, or claim restored state.
//! Remaining #248 work includes custody provision/load/delete API, multi-tab
//! renderer ownership, real-startup `startup_restore` with fail-closed policy
//! gating, and restart/corrupt/custody-unavailable integration proofs.
//!
//! Unix-only v1 follows the session restore store's 0700 directory, 0600
//! owner-checked files, non-symlink paths, lifetime exclusive flock, and
//! temp-write/fsync/atomic-install/directory-sync discipline. Provisioning uses
//! a no-replace hard link; revision updates use rename. All mutation is serialized
//! by that flock. Non-Unix platforms refuse to open rather than weaken it.

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::{Read, Write};
use std::num::NonZeroU64;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::{Mutex, MutexGuard};

use crate::session_restore::RestorePartitionHandle;

#[cfg(unix)]
const FILE_NAME: &str = "profile.registry";
#[cfg(unix)]
const LOCK_FILE_NAME: &str = ".lock";
#[cfg(unix)]
const MAGIC: &[u8; 8] = b"AIBPROF\0";
#[cfg(unix)]
const VERSION: u16 = 1;
#[cfg(unix)]
const RECORD_LEN: usize = 8 + 2 + 16 + 8 + 32;
#[cfg(unix)]
const MAX_FILE_BYTES: u64 = RECORD_LEN as u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileRegistryError {
    UnsafePath,
    Locked,
    UnsupportedPlatform,
    Corrupt,
    UnknownFormat,
    AlreadyProvisioned,
    StaleRevision,
    RevisionOverflow,
    EntropyFailed,
    WriteFailed,
    DurabilityUncertain,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Record {
    handle: RestorePartitionHandle,
    revision: NonZeroU64,
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record")
            .field("handle", &"[redacted]")
            .field("revision", &self.revision)
            .finish()
    }
}

impl Record {
    pub fn handle(&self) -> RestorePartitionHandle {
        self.handle
    }
    pub fn revision(&self) -> NonZeroU64 {
        self.revision
    }
}

#[cfg(unix)]
fn mode_of(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

#[cfg(unix)]
fn check_owner(metadata: &std::fs::Metadata) -> Result<(), ProfileRegistryError> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid takes no arguments and cannot fail.
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(ProfileRegistryError::UnsafePath);
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_dir(dir: &Path) -> Result<(), ProfileRegistryError> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() || mode_of(&meta) != 0o700 {
                return Err(ProfileRegistryError::UnsafePath);
            }
            check_owner(&meta)?;
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(_) => return Err(ProfileRegistryError::UnsafePath),
    }
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|_| ProfileRegistryError::WriteFailed)?;
    }
    let mut builder = std::fs::DirBuilder::new();
    use std::os::unix::fs::DirBuilderExt;
    builder.mode(0o700);
    match builder.create(dir) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(_) => return Err(ProfileRegistryError::WriteFailed),
    }
    let meta = std::fs::symlink_metadata(dir).map_err(|_| ProfileRegistryError::UnsafePath)?;
    if meta.file_type().is_symlink() || !meta.is_dir() || mode_of(&meta) != 0o700 {
        return Err(ProfileRegistryError::UnsafePath);
    }
    check_owner(&meta)
}

#[cfg(unix)]
fn acquire_lock(dir: &Path) -> Result<File, ProfileRegistryError> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let path = dir.join(LOCK_FILE_NAME);
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    let (file, created) = match opts.create_new(true).open(&path) {
        Ok(f) => (f, true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            opts.create_new(false);
            (
                opts.open(&path)
                    .map_err(|_| ProfileRegistryError::UnsafePath)?,
                false,
            )
        }
        Err(_) => return Err(ProfileRegistryError::UnsafePath),
    };
    let meta = file
        .metadata()
        .map_err(|_| ProfileRegistryError::UnsafePath)?;
    if !meta.is_file() {
        return Err(ProfileRegistryError::UnsafePath);
    }
    check_owner(&meta)?;
    if created {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| ProfileRegistryError::UnsafePath)?;
    } else if mode_of(&meta) != 0o600 {
        return Err(ProfileRegistryError::UnsafePath);
    }
    // SAFETY: the descriptor remains owned by `file`.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return if std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK) {
            Err(ProfileRegistryError::Locked)
        } else {
            Err(ProfileRegistryError::UnsafePath)
        };
    }
    Ok(file)
}

#[cfg(unix)]
fn validate_file(path: &Path) -> Result<bool, ProfileRegistryError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(ProfileRegistryError::UnsafePath),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || mode_of(&meta) != 0o600 {
        return Err(ProfileRegistryError::UnsafePath);
    }
    check_owner(&meta)?;
    Ok(true)
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), ProfileRegistryError> {
    File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|_| ProfileRegistryError::DurabilityUncertain)
}

// Four independently seeded FNV-1a words provide a bounded accidental-corruption
// checksum without adding a dependency. This is deliberately not authentication.
#[cfg(unix)]
fn checksum(bytes: &[u8]) -> [u8; 32] {
    let mut output = [0u8; 32];
    for lane in 0..4 {
        let mut hash = 0xcbf29ce484222325u64 ^ (lane as u64).wrapping_mul(0x9e3779b97f4a7c15);
        for byte in bytes {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
        output[lane * 8..lane * 8 + 8].copy_from_slice(&hash.to_be_bytes());
    }
    output
}

#[cfg(unix)]
fn encode(record: Record) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(RECORD_LEN);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&VERSION.to_be_bytes());
    bytes.extend_from_slice(&record.handle.to_shell_bytes());
    bytes.extend_from_slice(&record.revision.get().to_be_bytes());
    let digest = checksum(&bytes);
    bytes.extend_from_slice(&digest);
    bytes
}

#[cfg(unix)]
fn decode(bytes: &[u8]) -> Result<Record, ProfileRegistryError> {
    if bytes.len() < 10 {
        return Err(ProfileRegistryError::Corrupt);
    }
    if &bytes[..8] != MAGIC {
        return Err(ProfileRegistryError::UnknownFormat);
    }
    if u16::from_be_bytes([bytes[8], bytes[9]]) != VERSION {
        return Err(ProfileRegistryError::UnknownFormat);
    }
    if bytes.len() != RECORD_LEN {
        return Err(ProfileRegistryError::Corrupt);
    }
    if checksum(&bytes[..RECORD_LEN - 32]) != bytes[RECORD_LEN - 32..] {
        return Err(ProfileRegistryError::Corrupt);
    }
    let mut handle_bytes = [0u8; 16];
    handle_bytes.copy_from_slice(&bytes[10..26]);
    let handle = RestorePartitionHandle::from_shell_bytes(handle_bytes)
        .ok_or(ProfileRegistryError::Corrupt)?;
    let mut revision_bytes = [0u8; 8];
    revision_bytes.copy_from_slice(&bytes[26..34]);
    let revision =
        NonZeroU64::new(u64::from_be_bytes(revision_bytes)).ok_or(ProfileRegistryError::Corrupt)?;
    Ok(Record { handle, revision })
}

#[cfg(unix)]
fn read_record(path: &Path) -> Result<Option<Record>, ProfileRegistryError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    if !validate_file(path)? {
        return Ok(None);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NOFOLLOW);
    let file = opts
        .open(path)
        .map_err(|_| ProfileRegistryError::UnsafePath)?;
    let meta = file
        .metadata()
        .map_err(|_| ProfileRegistryError::UnsafePath)?;
    if !meta.is_file() || mode_of(&meta) != 0o600 {
        return Err(ProfileRegistryError::UnsafePath);
    }
    check_owner(&meta)?;
    let path_meta =
        std::fs::symlink_metadata(path).map_err(|_| ProfileRegistryError::UnsafePath)?;
    if path_meta.file_type().is_symlink()
        || meta.dev() != path_meta.dev()
        || meta.ino() != path_meta.ino()
    {
        return Err(ProfileRegistryError::UnsafePath);
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(ProfileRegistryError::Corrupt);
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ProfileRegistryError::UnsafePath)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(ProfileRegistryError::Corrupt);
    }
    decode(&bytes).map(Some)
}

#[cfg(unix)]
fn write_temp(dir: &Path, bytes: &[u8]) -> Result<PathBuf, ProfileRegistryError> {
    let mut nonce = [0u8; 8];
    use rand::TryRngCore;
    rand::rngs::OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|_| ProfileRegistryError::EntropyFailed)?;
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let tmp = dir.join(format!(".tmp-{suffix}"));
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|_| ProfileRegistryError::WriteFailed)?;
    if file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .is_err()
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(ProfileRegistryError::WriteFailed);
    }
    Ok(tmp)
}

#[cfg(unix)]
fn atomic_write(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), ProfileRegistryError> {
    validate_file(dest)?;
    let tmp = write_temp(dir, bytes)?;
    let result = std::fs::rename(&tmp, dest)
        .map_err(|_| ProfileRegistryError::WriteFailed)
        .and_then(|()| sync_dir(dir));
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

#[cfg(unix)]
pub struct ProfileRegistry {
    dir: PathBuf,
    _lock: File,
    ops: Mutex<()>,
}
#[cfg(not(unix))]
pub struct ProfileRegistry;
impl std::fmt::Debug for ProfileRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProfileRegistry(..)")
    }
}

#[cfg(unix)]
impl ProfileRegistry {
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, ProfileRegistryError> {
        let dir = dir.into();
        ensure_dir(&dir)?;
        let lock = acquire_lock(&dir)?;
        Ok(Self {
            dir,
            _lock: lock,
            ops: Mutex::new(()),
        })
    }
    fn lock_ops(&self) -> MutexGuard<'_, ()> {
        self.ops.lock().unwrap_or_else(|err| err.into_inner())
    }
    fn path(&self) -> PathBuf {
        self.dir.join(FILE_NAME)
    }
    pub fn load(&self) -> Result<Option<Record>, ProfileRegistryError> {
        read_record(&self.path())
    }
    pub fn provision(&self) -> Result<Record, ProfileRegistryError> {
        let _guard = self.lock_ops();
        let path = self.path();
        if validate_file(&path)? {
            return Err(ProfileRegistryError::AlreadyProvisioned);
        }
        let mut bytes = [0u8; 16];
        use rand::TryRngCore;
        rand::rngs::OsRng
            .try_fill_bytes(&mut bytes)
            .map_err(|_| ProfileRegistryError::EntropyFailed)?;
        let handle = RestorePartitionHandle::from_shell_bytes(bytes)
            .ok_or(ProfileRegistryError::EntropyFailed)?;
        let record = Record {
            handle,
            revision: NonZeroU64::new(1).ok_or(ProfileRegistryError::EntropyFailed)?,
        };
        let tmp = write_temp(&self.dir, &encode(record))?;
        let linked = match std::fs::hard_link(&tmp, &path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(ProfileRegistryError::AlreadyProvisioned)
            }
            Err(_) => Err(ProfileRegistryError::WriteFailed),
        };
        let removed = std::fs::remove_file(&tmp).map_err(|_| ProfileRegistryError::WriteFailed);
        linked?;
        removed?;
        sync_dir(&self.dir)?;
        Ok(record)
    }
    pub fn advance_revision(
        &self,
        expected: NonZeroU64,
    ) -> Result<NonZeroU64, ProfileRegistryError> {
        let _guard = self.lock_ops();
        let path = self.path();
        let current = read_record(&path)?.ok_or(ProfileRegistryError::StaleRevision)?;
        if current.revision != expected {
            return Err(ProfileRegistryError::StaleRevision);
        }
        let next = expected
            .get()
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(ProfileRegistryError::RevisionOverflow)?;
        atomic_write(
            &self.dir,
            &path,
            &encode(Record {
                revision: next,
                ..current
            }),
        )?;
        Ok(next)
    }
    pub fn lookup(
        &self,
        handle: RestorePartitionHandle,
    ) -> Result<Option<NonZeroU64>, ProfileRegistryError> {
        Ok(self
            .load()?
            .and_then(|record| (record.handle == handle).then_some(record.revision)))
    }
    pub fn delete(&self, expected: NonZeroU64) -> Result<bool, ProfileRegistryError> {
        let _guard = self.lock_ops();
        let path = self.path();
        let Some(record) = self.load()? else {
            return Ok(false);
        };
        if record.revision != expected {
            return Err(ProfileRegistryError::StaleRevision);
        }
        std::fs::remove_file(path).map_err(|_| ProfileRegistryError::WriteFailed)?;
        sync_dir(&self.dir)?;
        Ok(true)
    }
}

#[cfg(not(unix))]
impl ProfileRegistry {
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, ProfileRegistryError> {
        let _ = dir.into();
        Err(ProfileRegistryError::UnsupportedPlatform)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut nonce = [0u8; 8];
        use rand::TryRngCore;
        rand::rngs::OsRng
            .try_fill_bytes(&mut nonce)
            .expect("test entropy");
        std::env::temp_dir().join(format!(
            "aib-profile-registry-{tag}-{}",
            nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ))
    }
    fn rev(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).expect("nonzero")
    }
    fn unchanged(path: &Path, bytes: &[u8]) {
        assert_eq!(std::fs::read(path).expect("read fixture"), bytes);
    }

    #[test]
    fn restart_provision_and_duplicate_refusal() {
        let dir = temp_dir("restart");
        let record = {
            let registry = ProfileRegistry::open(&dir).expect("open");
            let r = registry.provision().expect("provision");
            assert_eq!(
                registry.provision(),
                Err(ProfileRegistryError::AlreadyProvisioned)
            );
            r
        };
        let registry = ProfileRegistry::open(&dir).expect("reopen");
        assert_eq!(registry.load().expect("load"), Some(record));
        drop(registry);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn revision_cas_overflow_and_temp_cleanup() {
        let dir = temp_dir("revision");
        let registry = ProfileRegistry::open(&dir).expect("open");
        registry.provision().expect("provision");
        let path = registry.path();
        let bytes = std::fs::read(&path).expect("file");
        assert_eq!(
            registry.advance_revision(rev(2)),
            Err(ProfileRegistryError::StaleRevision)
        );
        unchanged(&path, &bytes);
        assert_eq!(
            std::fs::read_dir(&dir)
                .expect("dir")
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
                .count(),
            0
        );
        assert_eq!(registry.advance_revision(rev(1)), Ok(rev(2)));
        drop(registry);
        let registry = ProfileRegistry::open(&dir).expect("reopen");
        let mut record = registry.load().expect("load").expect("present");
        assert_eq!(record.revision(), rev(2));
        record.revision = rev(u64::MAX);
        std::fs::write(&path, encode(record)).expect("overflow fixture");
        assert_eq!(
            registry.advance_revision(rev(u64::MAX)),
            Err(ProfileRegistryError::RevisionOverflow)
        );
        drop(registry);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn lookup_and_delete_cas() {
        let dir = temp_dir("lookup-delete");
        let registry = ProfileRegistry::open(&dir).expect("open");
        let record = registry.provision().expect("provision");
        assert_eq!(registry.lookup(record.handle()), Ok(Some(rev(1))));
        let foreign = RestorePartitionHandle::from_shell_bytes([9; 16]).expect("handle");
        assert_eq!(registry.lookup(foreign), Ok(None));
        let path = registry.path();
        let bytes = std::fs::read(&path).expect("file");
        assert_eq!(
            registry.delete(rev(2)),
            Err(ProfileRegistryError::StaleRevision)
        );
        unchanged(&path, &bytes);
        assert_eq!(registry.delete(rev(1)), Ok(true));
        assert_eq!(registry.load(), Ok(None));
        assert_eq!(registry.lookup(record.handle()), Ok(None));
        assert_eq!(registry.delete(rev(1)), Ok(false));
        drop(registry);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn corrupt_records_fail_closed() {
        use std::os::unix::fs::PermissionsExt;
        let cases = [
            ("truncated", vec![1, 2, 3], ProfileRegistryError::Corrupt),
            (
                "magic",
                {
                    let mut b = encode(Record {
                        handle: RestorePartitionHandle::from_shell_bytes([1; 16]).unwrap(),
                        revision: rev(1),
                    });
                    b[0] ^= 1;
                    b
                },
                ProfileRegistryError::UnknownFormat,
            ),
            (
                "version",
                {
                    let mut b = encode(Record {
                        handle: RestorePartitionHandle::from_shell_bytes([1; 16]).unwrap(),
                        revision: rev(1),
                    });
                    b[9] = 2;
                    b
                },
                ProfileRegistryError::UnknownFormat,
            ),
            (
                "zero-handle",
                {
                    let mut b = encode(Record {
                        handle: RestorePartitionHandle::from_shell_bytes([1; 16]).unwrap(),
                        revision: rev(1),
                    });
                    b[10..26].fill(0);
                    let sum = checksum(&b[..34]);
                    b[34..].copy_from_slice(&sum);
                    b
                },
                ProfileRegistryError::Corrupt,
            ),
            (
                "zero-revision",
                {
                    let mut b = encode(Record {
                        handle: RestorePartitionHandle::from_shell_bytes([1; 16]).unwrap(),
                        revision: rev(1),
                    });
                    b[26..34].fill(0);
                    let sum = checksum(&b[..34]);
                    b[34..].copy_from_slice(&sum);
                    b
                },
                ProfileRegistryError::Corrupt,
            ),
            (
                "checksum",
                {
                    let mut b = encode(Record {
                        handle: RestorePartitionHandle::from_shell_bytes([1; 16]).unwrap(),
                        revision: rev(1),
                    });
                    b[34] ^= 1;
                    b
                },
                ProfileRegistryError::Corrupt,
            ),
            (
                "oversized",
                vec![0; RECORD_LEN + 1],
                ProfileRegistryError::Corrupt,
            ),
        ];
        for (tag, bytes, expected) in cases {
            let dir = temp_dir(tag);
            let registry = ProfileRegistry::open(&dir).expect("open");
            let path = registry.path();
            std::fs::write(&path, bytes).expect("fixture");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("mode");
            assert_eq!(registry.load(), Err(expected), "{tag}");
            assert_eq!(
                registry.provision(),
                Err(ProfileRegistryError::AlreadyProvisioned),
                "{tag}"
            );
            drop(registry);
            std::fs::remove_dir_all(dir).expect("cleanup");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_paths_and_lock_contention_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = temp_dir("unsafe");
        let first = ProfileRegistry::open(&dir).expect("open");
        assert!(matches!(
            ProfileRegistry::open(&dir),
            Err(ProfileRegistryError::Locked)
        ));
        drop(first);
        let path = dir.join(FILE_NAME);
        let target = dir.join("target");
        std::fs::write(
            &target,
            encode(Record {
                handle: RestorePartitionHandle::from_shell_bytes([1; 16]).expect("handle"),
                revision: rev(1),
            }),
        )
        .expect("target");
        symlink(&target, &path).expect("symlink");
        let registry = ProfileRegistry::open(&dir).expect("open");
        assert_eq!(registry.load(), Err(ProfileRegistryError::UnsafePath));
        drop(registry);
        std::fs::remove_file(&path).expect("unlink");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(matches!(
            ProfileRegistry::open(&dir),
            Err(ProfileRegistryError::UnsafePath)
        ));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("restore mode");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}
