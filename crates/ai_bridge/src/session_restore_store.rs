//! Durable session-restore envelope store + startup seam
//! (ADR-0125 slice 3 wiring core).
//!
//! This is the smallest honest shell seam between the slice-2
//! encrypted envelope and the slice-3 apply core: atomic file
//! storage for sealed envelopes, delete/revoke tombstones, and
//! a startup chain `load -> open_envelope (identity rebinding)
//! -> plan_restore -> prepare_apply` whose only navigate-now
//! entry is the active tab's current entry, policy-gated by
//! the caller. Missing envelope means fresh start (`Ok(None)`);
//! corrupt, revoked, wrong-key, stale-revision, or
//! policy-denied input fails closed with no partial plan and
//! no substitute destination.
//!
//! What this deliberately does NOT do, because the shell
//! cannot yet: `browser_shell` has an initial shell-owned
//! `IdentityRegistry` allocation (ADR-0125 slice 4), but still
//! lacks multi-tab lifecycle and custody-key provisioning. The
//! durable profile/partition handle+revision registry is now
//! available, but nothing here is called at real startup and no
//! restored-session claim is made. The shell slice that adds
//! multi-tab identity must
//! supply: the profile directory, the expected partition
//! handle + revision from its own durable registry, a
//! [`RestoreKeyCustody`] backed by owner custody (OS keyring,
//! as with the encrypted jar KEK), the live binding lookup,
//! fresh tab allocation, and the destination policy check.
//! Custody keys never enter the renderer: `ai_bridge` is
//! shell-only in production (`tab_renderer` links it
//! dev-only), and this module exposes no key accessor.

use std::fs::File;
use std::io::{Read, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use ipc_proto::types::TabId;

use crate::identity::{IdentityRegistry, SessionId};
use crate::session_restore::{
    RestoreApplyError, RestoreApplyPlan, RestoreBinding, RestoreCustodyKey, RestoreEnvelopeError,
    RestoreError, RestoreNavigation, RestorePartitionHandle, SessionRestoreSnapshot,
    MAX_RESTORE_ENVELOPE_BYTES,
};

#[cfg(unix)]
const LOCK_FILE_NAME: &str = ".lock";
const ENVELOPE_SUFFIX: &str = ".envelope";
const TOMBSTONE_SUFFIX: &str = ".revoked";
const TOMBSTONE_BODY: &[u8] = b"revoked\n";

/// Why durable restore storage or startup failed. Every
/// variant is fail-closed; errors carry no key, URL, title,
/// or file-content text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreStoreError {
    /// Unsafe directory or file (symlink, wrong mode, wrong
    /// owner, or non-regular). Refused, never repaired.
    UnsafePath,
    /// Another process holds the exclusive store lock.
    Locked,
    /// Platform has no equivalent lock/ownership/durability
    /// discipline in v1 (non-Unix): opening refuses rather
    /// than silently weakening custody guarantees.
    UnsupportedPlatform,
    /// The partition handle has a durable tombstone; load and
    /// save refuse. Revocation is permanent for the handle:
    /// the shell must mint a fresh handle to restore again.
    Revoked,
    /// A write failed before the rename; the previous valid
    /// envelope (if any) is preserved byte-for-byte.
    WriteFailed,
    /// The rename/unlink took effect but the directory sync
    /// afterwards failed, so crash durability is uncertain:
    /// after a crash the previous state may reappear.
    DurabilityUncertain,
    /// Envelope removed or replaced while a load/startup was
    /// in flight (delete/revoke/replace during an external
    /// callback). The captured generation is stale; fail
    /// closed instead of returning the old snapshot.
    ConcurrentModification,
    /// Sealing/opening the envelope failed (authentication,
    /// malformed, rebind miss, invalid snapshot, entropy).
    Envelope(RestoreEnvelopeError),
}

impl From<RestoreEnvelopeError> for RestoreStoreError {
    fn from(err: RestoreEnvelopeError) -> Self {
        Self::Envelope(err)
    }
}

/// Why the startup chain produced no apply plan. `Ok(None)`
/// from [`startup_restore`] is the only fresh-start outcome;
/// every variant here is a hard fail-closed stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreStartupError {
    /// Storage/envelope layer refused (corrupt, revoked,
    /// wrong key, rebind miss, unsafe path, locked).
    Store(RestoreStoreError),
    /// Live-registry recheck refused (stale revision, foreign
    /// or disconnected session, partition mismatch).
    Plan(RestoreError),
    /// Apply preparation refused (policy denied the
    /// navigate-now entry, or fresh-tab allocation failed).
    Apply(RestoreApplyError),
    /// Custody has no key for this handle while an envelope
    /// exists. A fresh key is never silently generated over
    /// existing data.
    MissingCustodyKey,
    /// The envelope vanished between the existence check and
    /// the load (concurrent delete/revoke in another process
    /// or lifecycle). Typed fail-closed outcome, never a
    /// panic and never a silent fresh start over a session
    /// that existed when startup began.
    ConcurrentModification,
}

impl From<RestoreStoreError> for RestoreStartupError {
    fn from(err: RestoreStoreError) -> Self {
        Self::Store(err)
    }
}

/// Owner-custody source for envelope keys. The shell backs
/// this with the OS keyring (the same custody as the
/// encrypted jar KEK); tests use an in-memory fake. There is
/// no production mock: `None` means no key exists, and
/// startup over an existing envelope then fails closed.
pub trait RestoreKeyCustody {
    /// Load the custody key for `handle`, if one exists.
    fn load_key(&self, handle: &RestorePartitionHandle) -> Option<RestoreCustodyKey>;
}

#[cfg(unix)]
fn mode_of(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

#[cfg(unix)]
fn check_owner(metadata: &std::fs::Metadata) -> Result<(), RestoreStoreError> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid takes no arguments and cannot fail.
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(RestoreStoreError::UnsafePath);
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_owner(_metadata: &std::fs::Metadata) -> Result<(), RestoreStoreError> {
    Ok(())
}

#[cfg(unix)]
fn validate_existing_dir(dir: &Path) -> Result<(), RestoreStoreError> {
    let metadata = std::fs::symlink_metadata(dir).map_err(|_| RestoreStoreError::UnsafePath)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(RestoreStoreError::UnsafePath);
    }
    check_owner(&metadata)?;
    #[cfg(unix)]
    {
        if mode_of(&metadata) != 0o700 {
            return Err(RestoreStoreError::UnsafePath);
        }
        // Re-validate the opened object itself (O_NOFOLLOW +
        // O_DIRECTORY), binding the decision to the directory
        // we are about to use, not only to the path.
        use std::os::unix::fs::OpenOptionsExt;
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(dir)
            .map_err(|_| RestoreStoreError::UnsafePath)?;
        let opened = opened
            .metadata()
            .map_err(|_| RestoreStoreError::UnsafePath)?;
        if !opened.is_dir() || mode_of(&opened) != 0o700 {
            return Err(RestoreStoreError::UnsafePath);
        }
        check_owner(&opened)?;
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_dir(dir: &Path) -> Result<(), RestoreStoreError> {
    match std::fs::symlink_metadata(dir) {
        Ok(_) => return validate_existing_dir(dir),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(RestoreStoreError::UnsafePath),
    }
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|_| RestoreStoreError::WriteFailed)?;
    }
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
                    .map_err(|_| RestoreStoreError::WriteFailed)?;
            }
            validate_existing_dir(dir)
        }
        // Lost a creation race: validate as a foreign
        // directory, never chmod it.
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => validate_existing_dir(dir),
        Err(_) => Err(RestoreStoreError::WriteFailed),
    }
}

fn sync_dir(dir: &Path) -> Result<(), RestoreStoreError> {
    #[cfg(unix)]
    {
        File::open(dir)
            .and_then(|file| file.sync_all())
            .map_err(|_| RestoreStoreError::DurabilityUncertain)?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Open (creating if needed) the store lock file and take the
/// exclusive non-blocking `flock` for the store lifetime, so
/// two shell processes never race envelope writes.
#[cfg(unix)]
fn acquire_lock(dir: &Path) -> Result<File, RestoreStoreError> {
    let path = dir.join(LOCK_FILE_NAME);
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let created = options
        .create_new(true)
        .open(&path)
        .map(|file| (file, true));
    let (file, created) = match created {
        Ok(pair) => pair,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            options.create_new(false);
            (
                options
                    .open(&path)
                    .map_err(|_| RestoreStoreError::UnsafePath)?,
                false,
            )
        }
        Err(_) => return Err(RestoreStoreError::UnsafePath),
    };
    let metadata = file.metadata().map_err(|_| RestoreStoreError::UnsafePath)?;
    if !metadata.is_file() {
        return Err(RestoreStoreError::UnsafePath);
    }
    check_owner(&metadata)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if created {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|_| RestoreStoreError::UnsafePath)?;
        } else if mode_of(&metadata) != 0o600 {
            return Err(RestoreStoreError::UnsafePath);
        }
        use std::os::unix::io::AsRawFd;
        // SAFETY: fd is owned by `file`, which outlives the call.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let errno = std::io::Error::last_os_error().raw_os_error();
            if errno == Some(libc::EWOULDBLOCK) {
                return Err(RestoreStoreError::Locked);
            }
            return Err(RestoreStoreError::UnsafePath);
        }
    }
    #[cfg(not(unix))]
    let _ = created;
    Ok(file)
}

/// Validate a present store object: non-symlink regular file,
/// expected owner, mode exactly `0600`. Absent is `Ok(false)`;
/// any other lookup error propagates instead of being read as
/// absent.
fn validate_existing_regular_file(path: &Path) -> Result<bool, RestoreStoreError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(RestoreStoreError::UnsafePath),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(RestoreStoreError::UnsafePath);
    }
    check_owner(&metadata)?;
    #[cfg(unix)]
    if mode_of(&metadata) != 0o600 {
        return Err(RestoreStoreError::UnsafePath);
    }
    Ok(true)
}

/// Read an envelope file safely. `Ok(None)` = absent.
/// Oversized files are rejected from metadata before reading
/// and again after; the opened object must be the same file
/// the path check validated (dev+ino on Unix).
fn read_envelope_file(path: &Path) -> Result<Option<Vec<u8>>, RestoreStoreError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(RestoreStoreError::UnsafePath),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(RestoreStoreError::UnsafePath);
    }
    check_owner(&metadata)?;
    #[cfg(unix)]
    if mode_of(&metadata) != 0o600 {
        return Err(RestoreStoreError::UnsafePath);
    }
    if metadata.len() > MAX_RESTORE_ENVELOPE_BYTES as u64 {
        return Err(RestoreStoreError::Envelope(RestoreEnvelopeError::TooLarge));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .map_err(|_| RestoreStoreError::UnsafePath)?;
    let opened = file.metadata().map_err(|_| RestoreStoreError::UnsafePath)?;
    if !opened.is_file() || opened.len() > MAX_RESTORE_ENVELOPE_BYTES as u64 {
        return Err(RestoreStoreError::Envelope(RestoreEnvelopeError::TooLarge));
    }
    check_owner(&opened)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if mode_of(&opened) != 0o600
            || opened.dev() != metadata.dev()
            || opened.ino() != metadata.ino()
        {
            return Err(RestoreStoreError::UnsafePath);
        }
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.take(MAX_RESTORE_ENVELOPE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| RestoreStoreError::UnsafePath)?;
    if bytes.len() > MAX_RESTORE_ENVELOPE_BYTES {
        return Err(RestoreStoreError::Envelope(RestoreEnvelopeError::TooLarge));
    }
    Ok(Some(bytes))
}

/// Atomic replace: write a fresh `0600` temp file in the same
/// directory, fsync it, rename over the destination, then
/// sync the directory. A failure before the rename leaves the
/// destination byte-for-byte unchanged and removes the temp.
fn atomic_write(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), RestoreStoreError> {
    validate_existing_regular_file(dest)?;
    let mut nonce = [0u8; 8];
    {
        use rand::TryRngCore;
        rand::rngs::OsRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| RestoreStoreError::Envelope(RestoreEnvelopeError::EntropyFailed))?;
    }
    let tmp_name = format!(
        ".tmp-{}",
        nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    let tmp = dir.join(tmp_name);
    let write_tmp = || -> Result<(), RestoreStoreError> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|_| RestoreStoreError::WriteFailed)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|_| RestoreStoreError::WriteFailed)?;
        }
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| RestoreStoreError::WriteFailed)?;
        Ok(())
    };
    if let Err(err) = write_tmp() {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if std::fs::rename(&tmp, dest).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(RestoreStoreError::WriteFailed);
    }
    sync_dir(dir)
}

fn remove_and_sync(dir: &Path, path: &Path) -> Result<bool, RestoreStoreError> {
    if !validate_existing_regular_file(path)? {
        return Ok(false);
    }
    std::fs::remove_file(path).map_err(|_| RestoreStoreError::WriteFailed)?;
    sync_dir(dir)?;
    Ok(true)
}

fn handle_hex(handle: &RestorePartitionHandle) -> String {
    handle
        .to_shell_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Durable store for sealed restore envelopes, one file per
/// partition handle inside a `0700` profile directory. The
/// filename carries no authority: opening still requires the
/// expected handle, the custody key, AEAD authentication, the
/// shell lookup, and the live-registry rechecks.
pub struct RestoreEnvelopeStore {
    dir: PathBuf,
    // Held for the store lifetime; dropping releases the flock.
    _lock: File,
    // Serializes &self lifecycle operations within this
    // process (save/load/delete/revoke/startup), so a
    // concurrent delete cannot interleave inside a startup
    // exists->load sequence. Cross-process exclusion is the
    // flock above.
    ops: Mutex<()>,
}

impl std::fmt::Debug for RestoreEnvelopeStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RestoreEnvelopeStore(..)")
    }
}

impl RestoreEnvelopeStore {
    /// Open (creating if needed) the store directory and take
    /// the exclusive store lock. A foreign, symlinked, or
    /// wrong-mode directory is refused, never repaired.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, RestoreStoreError> {
        // Fail closed where lock/ownership/mode/durability
        // discipline has no equivalent implementation yet;
        // never report durable custody on a weaker path.
        #[cfg(not(unix))]
        {
            let _ = dir.into();
            return Err(RestoreStoreError::UnsupportedPlatform);
        }
        #[cfg(unix)]
        {
            let dir = dir.into();
            ensure_dir(&dir)?;
            let lock = acquire_lock(&dir)?;
            Ok(Self {
                dir,
                _lock: lock,
                ops: Mutex::new(()),
            })
        }
    }

    fn lock_ops(&self) -> MutexGuard<'_, ()> {
        // Poisoning only follows a panic while holding the
        // guard; the on-disk state stays fail-closed either
        // way, so recover the guard instead of panicking.
        self.ops.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn envelope_path(&self, handle: &RestorePartitionHandle) -> PathBuf {
        self.dir
            .join(format!("{}{ENVELOPE_SUFFIX}", handle_hex(handle)))
    }

    fn tombstone_path(&self, handle: &RestorePartitionHandle) -> PathBuf {
        self.dir
            .join(format!("{}{TOMBSTONE_SUFFIX}", handle_hex(handle)))
    }

    fn is_revoked(&self, handle: &RestorePartitionHandle) -> Result<bool, RestoreStoreError> {
        validate_existing_regular_file(&self.tombstone_path(handle))
    }

    /// Revalidate the captured envelope generation after an
    /// external callback: tombstone present = Revoked,
    /// envelope removed/replaced = ConcurrentModification.
    /// Caller must NOT hold the ops guard (this takes it).
    fn revalidate_captured(
        &self,
        handle: &RestorePartitionHandle,
        captured: &[u8],
    ) -> Result<(), RestoreStoreError> {
        let _guard = self.lock_ops();
        if self.is_revoked(handle)? {
            return Err(RestoreStoreError::Revoked);
        }
        match read_envelope_file(&self.envelope_path(handle))? {
            Some(current) if current == captured => Ok(()),
            _ => Err(RestoreStoreError::ConcurrentModification),
        }
    }

    /// Serialize one lifecycle operation against concurrent
    /// `&self` operations in this process.
    pub fn save(
        &self,
        snapshot: &SessionRestoreSnapshot,
        handle: RestorePartitionHandle,
        key: &RestoreCustodyKey,
    ) -> Result<(), RestoreStoreError> {
        let _guard = self.lock_ops();
        self.save_locked(snapshot, handle, key)
    }

    pub fn exists(&self, handle: &RestorePartitionHandle) -> Result<bool, RestoreStoreError> {
        let _guard = self.lock_ops();
        self.exists_locked(handle)
    }

    pub fn load(
        &self,
        handle: RestorePartitionHandle,
        key: &RestoreCustodyKey,
        lookup: &mut dyn FnMut(&RestorePartitionHandle) -> Option<RestoreBinding>,
    ) -> Result<Option<SessionRestoreSnapshot>, RestoreStoreError> {
        // Read bytes under the ops guard, then authenticate +
        // rebind outside it: the shell lookup is an external
        // callback and must never run under the guard (it may
        // re-enter store operations). Revocation is rechecked
        // after opening so a revoke landing mid-load still
        // fails closed.
        let bytes = {
            let _guard = self.lock_ops();
            self.read_locked(&handle)?
        };
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let snapshot = SessionRestoreSnapshot::open_envelope(&bytes, handle, key, lookup)?;
        self.revalidate_captured(&handle, &bytes)?;
        Ok(Some(snapshot))
    }

    pub fn delete(&self, handle: &RestorePartitionHandle) -> Result<bool, RestoreStoreError> {
        let _guard = self.lock_ops();
        self.delete_locked(handle)
    }

    pub fn revoke(&self, handle: &RestorePartitionHandle) -> Result<(), RestoreStoreError> {
        let _guard = self.lock_ops();
        self.revoke_locked(handle)
    }

    /// Seal `snapshot` under `key` and atomically persist it
    /// for `handle`, replacing any previous envelope. Refuses
    /// over a tombstone: a revoked handle never regains data.
    fn save_locked(
        &self,
        snapshot: &SessionRestoreSnapshot,
        handle: RestorePartitionHandle,
        key: &RestoreCustodyKey,
    ) -> Result<(), RestoreStoreError> {
        if self.is_revoked(&handle)? {
            return Err(RestoreStoreError::Revoked);
        }
        let envelope = snapshot.seal_envelope(handle, key)?;
        atomic_write(&self.dir, &self.envelope_path(&handle), &envelope)
    }

    /// Whether an envelope file exists for `handle` (without
    /// opening it). Tombstoned handles report `Revoked`.
    fn exists_locked(&self, handle: &RestorePartitionHandle) -> Result<bool, RestoreStoreError> {
        if self.is_revoked(handle)? {
            return Err(RestoreStoreError::Revoked);
        }
        validate_existing_regular_file(&self.envelope_path(handle))
    }

    /// Load and open the envelope for `handle`: `Ok(None)` is
    /// the fresh-start outcome (no envelope stored). Corrupt,
    /// tampered, wrong-key, foreign, or revoked data fails
    /// closed and the file is preserved for inspection.
    /// Read sealed bytes under the ops guard (caller holds
    /// it). No external callback runs here.
    fn read_locked(
        &self,
        handle: &RestorePartitionHandle,
    ) -> Result<Option<Vec<u8>>, RestoreStoreError> {
        if self.is_revoked(handle)? {
            return Err(RestoreStoreError::Revoked);
        }
        read_envelope_file(&self.envelope_path(handle))
    }

    /// Delete the envelope for `handle` (logout / clear
    /// history). Idempotent; returns whether a file was
    /// removed. Deleting the envelope, the handle mapping, or
    /// the custody key each independently prevents restore.
    fn delete_locked(&self, handle: &RestorePartitionHandle) -> Result<bool, RestoreStoreError> {
        remove_and_sync(&self.dir, &self.envelope_path(handle))
    }

    /// Revoke `handle` permanently: write the tombstone first
    /// (so a crash mid-revoke still fails closed), then delete
    /// the envelope. Later load/save for this handle refuse;
    /// the shell must mint a fresh handle to restore again.
    fn revoke_locked(&self, handle: &RestorePartitionHandle) -> Result<(), RestoreStoreError> {
        if !self.is_revoked(handle)? {
            atomic_write(&self.dir, &self.tombstone_path(handle), TOMBSTONE_BODY)?;
        }
        remove_and_sync(&self.dir, &self.envelope_path(handle))?;
        Ok(())
    }
}

/// Startup restore chain (ADR-0125 slice 3 seam): load the
/// durable envelope, authenticate and rebind identity by
/// shell lookup, recheck the live registry at the exact
/// expected revision, then prepare the apply plan with fresh
/// tab IDs and the caller's destination-policy gate on the
/// one navigate-now entry.
///
/// `Ok(None)` means no envelope is stored (fresh start).
/// Everything else that goes wrong — corrupt/revoked data,
/// missing custody key over existing data, stale revision,
/// foreign session, policy denial, allocation failure — is
/// an error with no partial plan; the caller must not
/// substitute another destination or silently start over the
/// stored session. The returned plan still requires the
/// shell to respawn fresh renderers and navigate through the
/// normal gate; this function navigates nothing itself.
#[allow(clippy::too_many_arguments)]
pub fn startup_restore(
    store: &RestoreEnvelopeStore,
    handle: RestorePartitionHandle,
    custody: &dyn RestoreKeyCustody,
    lookup: &mut dyn FnMut(&RestorePartitionHandle) -> Option<RestoreBinding>,
    registry: &IdentityRegistry,
    session: SessionId,
    expected_revision: NonZeroU64,
    allocate: &mut dyn FnMut() -> Option<TabId>,
    policy: &mut dyn FnMut(&RestoreNavigation) -> bool,
) -> Result<Option<RestoreApplyPlan>, RestoreStartupError> {
    // External callbacks (custody load_key, shell lookup,
    // allocator, policy) never run under the ops guard: they
    // may re-enter store operations and would deadlock.
    // Guarded phases are exists-check and byte-read only; a
    // vanish between them is typed ConcurrentModification,
    // and revocation is rechecked after authentication so a
    // revoke landing mid-startup still fails closed.
    {
        let _guard = store.lock_ops();
        if !store.exists_locked(&handle)? {
            return Ok(None);
        }
    }
    let key = custody
        .load_key(&handle)
        .ok_or(RestoreStartupError::MissingCustodyKey)?;
    let bytes = {
        let _guard = store.lock_ops();
        store
            .read_locked(&handle)?
            .ok_or(RestoreStartupError::ConcurrentModification)?
    };
    let snapshot = SessionRestoreSnapshot::open_envelope(&bytes, handle, &key, lookup)
        .map_err(RestoreStoreError::from)?;
    // Delete/revoke/replace during custody/lookup callbacks
    // must not resurrect the captured generation.
    store.revalidate_captured(&handle, &bytes)?;
    let plan = snapshot
        .plan_restore(registry, session, expected_revision)
        .map_err(RestoreStartupError::Plan)?;
    let apply = plan
        .prepare_apply(allocate, policy)
        .map_err(RestoreStartupError::Apply)?;
    // Allocator/policy are external callbacks too: revalidate
    // tombstone + captured generation once more before
    // returning a plan the shell would navigate from.
    store.revalidate_captured(&handle, &bytes)?;
    Ok(Some(apply))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_restore::{RestoreHistoryInput, RestoreTabInput};

    struct FakeCustody(Option<u8>);
    impl RestoreKeyCustody for FakeCustody {
        fn load_key(&self, _handle: &RestorePartitionHandle) -> Option<RestoreCustodyKey> {
            self.0
                .map(|byte| RestoreCustodyKey::from_custody_bytes([byte; 32]))
        }
    }

    fn revision(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).expect("nonzero revision")
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let mut nonce = [0u8; 8];
        use rand::TryRngCore;
        rand::rngs::OsRng
            .try_fill_bytes(&mut nonce)
            .expect("entropy");
        let dir = std::env::temp_dir().join(format!(
            "aib-restore-store-{tag}-{}",
            nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    struct Fixture {
        dir: PathBuf,
        store: RestoreEnvelopeStore,
        registry: IdentityRegistry,
        binding: RestoreBinding,
        session: SessionId,
        handle: RestorePartitionHandle,
        snapshot: SessionRestoreSnapshot,
    }

    fn fixture(tag: &str) -> Fixture {
        let dir = temp_dir(tag);
        let store = RestoreEnvelopeStore::open(&dir).expect("store open");
        let mut registry = IdentityRegistry::new().expect("registry");
        let (agent, partition) = registry.register_agent().expect("agent");
        let session = registry.connect(agent).expect("session");
        let binding = RestoreBinding::new(agent, partition);
        let snapshot = SessionRestoreSnapshot::new(
            binding,
            revision(9),
            vec![
                RestoreTabInput {
                    source_tab: TabId(41),
                    history: vec![
                        RestoreHistoryInput::new("https://example.com/a?token=secret"),
                        RestoreHistoryInput::new("https://example.com/b"),
                    ],
                    cursor: 1,
                    active: true,
                },
                RestoreTabInput {
                    source_tab: TabId(42),
                    history: vec![RestoreHistoryInput::new("about:blank")],
                    cursor: 0,
                    active: false,
                },
            ],
        )
        .expect("snapshot");
        let handle = RestorePartitionHandle::from_shell_bytes([7u8; 16]).expect("handle");
        Fixture {
            dir,
            store,
            registry,
            binding,
            session,
            handle,
            snapshot,
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn key(byte: u8) -> RestoreCustodyKey {
        RestoreCustodyKey::from_custody_bytes([byte; 32])
    }

    #[cfg(unix)]
    #[test]
    fn startup_missing_envelope_is_fresh_start() {
        let fx = fixture("missing");
        let mut lookup = |_: &RestorePartitionHandle| Some(fx.binding);
        let mut next = 100u64;
        let plan = startup_restore(
            &fx.store,
            fx.handle,
            &FakeCustody(Some(3)),
            &mut lookup,
            &fx.registry,
            fx.session,
            revision(9),
            &mut || {
                next += 1;
                Some(TabId(next))
            },
            &mut |_| true,
        )
        .expect("fresh start");
        assert!(plan.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn startup_roundtrip_navigate_now_policy_gated() {
        let fx = fixture("roundtrip");
        fx.store
            .save(&fx.snapshot, fx.handle, &key(3))
            .expect("save");
        // Query strings exist only inside ciphertext on disk.
        let raw = std::fs::read(fx.store.envelope_path(&fx.handle)).expect("raw envelope");
        assert!(!raw.windows(6).any(|w| w == b"secret"));

        let mut lookup = |_: &RestorePartitionHandle| Some(fx.binding);
        let mut next = 100u64;
        let mut policy_calls = 0;
        let plan = startup_restore(
            &fx.store,
            fx.handle,
            &FakeCustody(Some(3)),
            &mut lookup,
            &fx.registry,
            fx.session,
            revision(9),
            &mut || {
                next += 1;
                Some(TabId(next))
            },
            &mut |entry| {
                policy_calls += 1;
                entry.url() == "https://example.com/b"
            },
        )
        .expect("startup")
        .expect("plan");
        assert_eq!(policy_calls, 1, "only navigate-now is policy-checked");
        assert_eq!(plan.tabs().len(), 2);
        let active = plan.active_tab();
        assert_eq!(active.discarded_source_tab(), TabId(41));
        assert_ne!(active.fresh_tab(), TabId(41));
        assert_eq!(
            active.navigate_now().map(|entry| entry.url()),
            Some("https://example.com/b")
        );
        // Inactive tab stays lazy behind gate_traversal.
        let inactive = plan
            .tabs()
            .iter()
            .find(|tab| !tab.active())
            .expect("inactive");
        assert!(inactive.navigate_now().is_none());
        assert!(inactive.gate_traversal(0, &mut |_| true).is_ok());
        assert_eq!(
            inactive.gate_traversal(0, &mut |_| false),
            Err(RestoreApplyError::PolicyDenied)
        );
    }

    #[cfg(unix)]
    #[test]
    fn startup_corrupt_revoked_wrong_key_missing_key_fail_closed() {
        let fx = fixture("failclosed");
        fx.store
            .save(&fx.snapshot, fx.handle, &key(3))
            .expect("save");
        let mut lookup = |_: &RestorePartitionHandle| Some(fx.binding);
        let mut alloc = || Some(TabId(101));

        // Missing custody key over existing data.
        assert_eq!(
            startup_restore(
                &fx.store,
                fx.handle,
                &FakeCustody(None),
                &mut lookup,
                &fx.registry,
                fx.session,
                revision(9),
                &mut alloc,
                &mut |_| true,
            ),
            Err(RestoreStartupError::MissingCustodyKey)
        );
        // Wrong custody key.
        assert_eq!(
            startup_restore(
                &fx.store,
                fx.handle,
                &FakeCustody(Some(4)),
                &mut lookup,
                &fx.registry,
                fx.session,
                revision(9),
                &mut alloc,
                &mut |_| true,
            ),
            Err(RestoreStartupError::Store(RestoreStoreError::Envelope(
                RestoreEnvelopeError::AuthenticationFailed
            )))
        );
        // Corrupt one ciphertext byte: fail closed, file preserved.
        let path = fx.store.envelope_path(&fx.handle);
        let mut raw = std::fs::read(&path).expect("raw");
        let last = raw.len() - 1;
        raw[last] ^= 1;
        std::fs::write(&path, &raw).expect("corrupt");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("mode");
        }
        assert!(matches!(
            startup_restore(
                &fx.store,
                fx.handle,
                &FakeCustody(Some(3)),
                &mut lookup,
                &fx.registry,
                fx.session,
                revision(9),
                &mut alloc,
                &mut |_| true,
            ),
            Err(RestoreStartupError::Store(RestoreStoreError::Envelope(
                RestoreEnvelopeError::AuthenticationFailed
            )))
        ));
        assert_eq!(std::fs::read(&path).expect("preserved"), raw);

        // Revoke: tombstone first, envelope gone, save/load refuse.
        fx.store.revoke(&fx.handle).expect("revoke");
        assert!(!path.exists());
        assert_eq!(
            fx.store.save(&fx.snapshot, fx.handle, &key(3)),
            Err(RestoreStoreError::Revoked)
        );
        assert_eq!(
            startup_restore(
                &fx.store,
                fx.handle,
                &FakeCustody(Some(3)),
                &mut lookup,
                &fx.registry,
                fx.session,
                revision(9),
                &mut alloc,
                &mut |_| true,
            ),
            Err(RestoreStartupError::Store(RestoreStoreError::Revoked))
        );
        // Revoke is idempotent.
        fx.store.revoke(&fx.handle).expect("revoke again");
    }

    #[cfg(unix)]
    #[test]
    fn startup_stale_revision_and_policy_denial_fail_closed() {
        let fx = fixture("stale");
        fx.store
            .save(&fx.snapshot, fx.handle, &key(3))
            .expect("save");
        let mut lookup = |_: &RestorePartitionHandle| Some(fx.binding);
        let mut alloc = || Some(TabId(101));
        assert_eq!(
            startup_restore(
                &fx.store,
                fx.handle,
                &FakeCustody(Some(3)),
                &mut lookup,
                &fx.registry,
                fx.session,
                revision(8),
                &mut alloc,
                &mut |_| true,
            ),
            Err(RestoreStartupError::Plan(RestoreError::StaleRevision))
        );
        assert_eq!(
            startup_restore(
                &fx.store,
                fx.handle,
                &FakeCustody(Some(3)),
                &mut lookup,
                &fx.registry,
                fx.session,
                revision(9),
                &mut alloc,
                &mut |_| false,
            ),
            Err(RestoreStartupError::Apply(RestoreApplyError::PolicyDenied))
        );
        // Rebind miss (logged out / mapping deleted).
        let mut miss = |_: &RestorePartitionHandle| None;
        assert_eq!(
            startup_restore(
                &fx.store,
                fx.handle,
                &FakeCustody(Some(3)),
                &mut miss,
                &fx.registry,
                fx.session,
                revision(9),
                &mut alloc,
                &mut |_| true,
            ),
            Err(RestoreStartupError::Store(RestoreStoreError::Envelope(
                RestoreEnvelopeError::RebindMiss
            )))
        );
    }

    #[cfg(unix)]
    #[test]
    fn delete_is_idempotent_and_store_lock_excludes_second_open() {
        let fx = fixture("delete");
        fx.store
            .save(&fx.snapshot, fx.handle, &key(3))
            .expect("save");
        assert!(fx.store.exists(&fx.handle).expect("exists"));
        assert!(fx.store.delete(&fx.handle).expect("delete"));
        assert!(!fx.store.delete(&fx.handle).expect("delete again"));
        assert!(!fx.store.exists(&fx.handle).expect("gone"));
        // Second open of the same directory is refused while
        // the first store holds the flock (Unix; on other
        // platforms the lock is advisory-only in v1).
        #[cfg(unix)]
        assert_eq!(
            RestoreEnvelopeStore::open(&fx.dir).map(|_| ()),
            Err(RestoreStoreError::Locked)
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_envelope_and_wrong_mode_dir_refused() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture("symlink");
        fx.store
            .save(&fx.snapshot, fx.handle, &key(3))
            .expect("save");
        let path = fx.store.envelope_path(&fx.handle);
        let target = fx.dir.join("elsewhere");
        std::fs::rename(&path, &target).expect("move");
        std::os::unix::fs::symlink(&target, &path).expect("symlink");
        let mut lookup = |_: &RestorePartitionHandle| Some(fx.binding);
        assert_eq!(
            fx.store.load(fx.handle, &key(3), &mut lookup).map(|_| ()),
            Err(RestoreStoreError::UnsafePath)
        );
        // Wrong-mode store directory is refused, never chmodded.
        let loose = temp_dir("loose");
        std::fs::create_dir_all(&loose).expect("mkdir");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(
            RestoreEnvelopeStore::open(&loose).map(|_| ()),
            Err(RestoreStoreError::UnsafePath)
        );
        let _ = std::fs::remove_dir_all(&loose);
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_delete_during_startup_never_panics() {
        // Regression (Dot R1/R2 P2): exists->load racing a
        // delete used to panic on expect. Ops are serialized
        // in-process and a vanished envelope is a typed
        // outcome; every interleaving must end in plan,
        // fresh-start, or ConcurrentModification.
        let fx = fixture("race");
        let race_dir = temp_dir("race-store");
        let store = std::sync::Arc::new(RestoreEnvelopeStore::open(&race_dir).expect("store"));
        store.save(&fx.snapshot, fx.handle, &key(3)).expect("save");
        let deleter_store = std::sync::Arc::clone(&store);
        let handle = fx.handle;
        let deleter = std::thread::spawn(move || deleter_store.delete(&handle));
        for _ in 0..50 {
            let mut lookup = |_: &RestorePartitionHandle| Some(fx.binding);
            let mut next = 200u64;
            let outcome = startup_restore(
                &store,
                fx.handle,
                &FakeCustody(Some(3)),
                &mut lookup,
                &fx.registry,
                fx.session,
                revision(9),
                &mut || {
                    next += 1;
                    Some(TabId(next))
                },
                &mut |_| true,
            );
            assert!(
                matches!(
                    outcome,
                    Ok(Some(_))
                        | Ok(None)
                        | Err(RestoreStartupError::ConcurrentModification)
                        | Err(RestoreStartupError::Store(
                            RestoreStoreError::ConcurrentModification
                        ))
                ),
                "unexpected startup outcome: {outcome:?}"
            );
        }
        deleter.join().expect("deleter thread").expect("delete");
        // After delete settles, startup is a clean fresh start.
        let mut lookup = |_: &RestorePartitionHandle| Some(fx.binding);
        assert!(startup_restore(
            &store,
            fx.handle,
            &FakeCustody(Some(3)),
            &mut lookup,
            &fx.registry,
            fx.session,
            revision(9),
            &mut || Some(TabId(999)),
            &mut |_| true,
        )
        .expect("fresh after delete")
        .is_none());
        drop(store);
        let _ = std::fs::remove_dir_all(&race_dir);
    }

    #[cfg(not(unix))]
    #[test]
    fn non_unix_open_fails_closed_unsupported() {
        let dir = temp_dir("unsupported");
        assert_eq!(
            RestoreEnvelopeStore::open(&dir).map(|_| ()),
            Err(RestoreStoreError::UnsupportedPlatform)
        );
    }

    #[cfg(unix)]
    #[test]
    fn custody_and_lookup_may_reenter_store_without_deadlock() {
        // Regression (Dot R3 P2): external callbacks ran under
        // the ops Mutex; a custody/lookup that re-enters
        // exists() deadlocked. Bounded: if this regresses the
        // test hangs and CI times out rather than passing.
        let fx = fixture("reentry");
        fx.store
            .save(&fx.snapshot, fx.handle, &key(3))
            .expect("save");
        struct ReentrantCustody<'a>(&'a RestoreEnvelopeStore);
        impl RestoreKeyCustody for ReentrantCustody<'_> {
            fn load_key(&self, handle: &RestorePartitionHandle) -> Option<RestoreCustodyKey> {
                assert!(self.0.exists(handle).expect("reentrant exists"));
                Some(RestoreCustodyKey::from_custody_bytes([3u8; 32]))
            }
        }
        let store_ref = &fx.store;
        let mut lookup = |handle: &RestorePartitionHandle| {
            assert!(store_ref.exists(handle).expect("reentrant exists"));
            Some(fx.binding)
        };
        let mut next = 554u64;
        let plan = startup_restore(
            &fx.store,
            fx.handle,
            &ReentrantCustody(&fx.store),
            &mut lookup,
            &fx.registry,
            fx.session,
            revision(9),
            &mut || {
                next += 1;
                Some(TabId(next))
            },
            &mut |_| true,
        )
        .expect("startup with reentrant callbacks")
        .expect("plan");
        assert_eq!(plan.active_tab().fresh_tab(), TabId(555));
    }

    #[cfg(unix)]
    #[test]
    fn delete_revoke_replace_during_callbacks_fail_closed() {
        // Regression (Dot R4 P2): final revalidation was
        // tombstone-only, so delete/replace during a callback
        // could still return the old snapshot/plan.
        // Delete during lookup.
        let fx = fixture("cb-delete");
        fx.store
            .save(&fx.snapshot, fx.handle, &key(3))
            .expect("save");
        let store_ref = &fx.store;
        let mut lookup = |handle: &RestorePartitionHandle| {
            store_ref.delete(handle).expect("delete in lookup");
            Some(fx.binding)
        };
        assert_eq!(
            startup_restore(
                &fx.store,
                fx.handle,
                &FakeCustody(Some(3)),
                &mut lookup,
                &fx.registry,
                fx.session,
                revision(9),
                &mut || Some(TabId(601)),
                &mut |_| true,
            )
            .map(|_| ()),
            Err(RestoreStartupError::Store(
                RestoreStoreError::ConcurrentModification
            ))
        );
        // Revoke during policy (after prepare_apply).
        let fx = fixture("cb-revoke");
        fx.store
            .save(&fx.snapshot, fx.handle, &key(3))
            .expect("save");
        let mut lookup = |_: &RestorePartitionHandle| Some(fx.binding);
        let mut next = 700u64;
        let outcome = startup_restore(
            &fx.store,
            fx.handle,
            &FakeCustody(Some(3)),
            &mut lookup,
            &fx.registry,
            fx.session,
            revision(9),
            &mut || {
                next += 1;
                Some(TabId(next))
            },
            &mut |_| {
                fx.store.revoke(&fx.handle).expect("revoke in policy");
                true
            },
        );
        assert_eq!(
            outcome.map(|_| ()),
            Err(RestoreStartupError::Store(RestoreStoreError::Revoked))
        );
        // Replace with a newer revision during policy.
        let fx = fixture("cb-replace");
        fx.store
            .save(&fx.snapshot, fx.handle, &key(3))
            .expect("save");
        let newer = SessionRestoreSnapshot::new(
            fx.binding,
            revision(10),
            vec![RestoreTabInput {
                source_tab: TabId(41),
                history: vec![RestoreHistoryInput::new("https://example.com/c")],
                cursor: 0,
                active: true,
            }],
        )
        .expect("newer snapshot");
        let mut lookup = |_: &RestorePartitionHandle| Some(fx.binding);
        let mut next = 800u64;
        let outcome = startup_restore(
            &fx.store,
            fx.handle,
            &FakeCustody(Some(3)),
            &mut lookup,
            &fx.registry,
            fx.session,
            revision(9),
            &mut || {
                next += 1;
                Some(TabId(next))
            },
            &mut |_| {
                fx.store.save(&newer, fx.handle, &key(3)).expect("replace");
                true
            },
        );
        assert_eq!(
            outcome.map(|_| ()),
            Err(RestoreStartupError::Store(
                RestoreStoreError::ConcurrentModification
            ))
        );
    }
}
