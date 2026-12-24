//! Clip library storage cap enforcement.
//!
//! Measures the combined size of recorded clips in the output directory (recursively) and
//! enforces the configured [`cliprs_common::StorageConfig`] cap before a new clip save is
//! dispatched, applying the configured [`StorageCapPolicy`]:
//!
//! - [`StorageCapPolicy::DiscardOldest`] deletes the oldest clips until the new clip fits. The
//!   set of clips to delete is planned first, so the library is left untouched when even
//!   deleting every eligible clip would not make room.
//! - [`StorageCapPolicy::Block`] and [`StorageCapPolicy::Ask`] report
//!   [`StorageEnforcement::CapReached`] so the caller can reject the save or prompt the user.
//! - [`StorageCapPolicy::Override`] and a session-scoped temporary override
//!   ([`StorageManager::grant_temporary_override`]) bypass the cap.
//!
//! Only normal visible `.mp4` / `.webm` clip files count toward the cap; hidden files, in-flight
//! `.part` temporaries, symlinks, and other file types are ignored.
//!
//! # Concurrency
//!
//! All checks, deletions, and byte reservations are serialized behind one mutex. A successful
//! [`StorageManager::enforce_before_save_for_path`] returns a [`StorageReservation`] covering
//! the incoming clip's estimated bytes; callers must keep it alive until the export finishes
//! (success or failure). Until then the bytes are counted as in-flight, so two concurrent saves
//! cannot both pass the cap check. Reservations are also reconciled against the final output
//! path to avoid double counting a finished file that is still held by its caller.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cliprs_common::StorageCapPolicy;
use parking_lot::Mutex;

/// Maximum directory depth walked when measuring the clip library. Guards against pathological
/// or reparse-point directory cycles.
const MAX_WALK_DEPTH: usize = 32;

/// Policy outcome of a storage-cap enforcement check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageEnforcement {
    /// The save may proceed within the cap (or the cap is disabled/overridden).
    Allowed,
    /// Oldest clips were deleted to make room; the save may proceed.
    DiscardedOldest {
        /// Paths of the deleted clip files (oldest first).
        deleted: Vec<PathBuf>,
        /// Total bytes freed by the deletions.
        freed_bytes: u64,
    },
    /// The save would exceed the cap and the policy requires rejection or a user decision.
    CapReached {
        /// Combined size of clips currently in the output directory.
        usage_bytes: u64,
        /// Configured storage cap in bytes.
        cap_bytes: u64,
    },
}

/// Result of enforcing the cap, including the byte reservation that keeps a concurrent save
/// from passing the same check. Keep the reservation alive until the export reports completion.
#[derive(Debug)]
pub struct StorageDecision {
    /// Policy outcome.
    pub enforcement: StorageEnforcement,
    /// In-flight byte reservation for the incoming clip (`None` when the cap is disabled,
    /// overridden, or the save was rejected).
    pub reservation: Option<StorageReservation>,
}

impl StorageDecision {
    fn without_reservation(enforcement: StorageEnforcement) -> Self {
        Self {
            enforcement,
            reservation: None,
        }
    }
}

/// In-flight reservation of an estimated clip size. Dropping it releases the reserved bytes.
#[derive(Debug)]
pub struct StorageReservation {
    state: Arc<Mutex<StorageState>>,
    id: u64,
    path: Option<PathBuf>,
    bytes: u64,
}

impl StorageReservation {
    /// Estimated bytes reserved for the pending export.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Final output path of the pending export, when known.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

impl Drop for StorageReservation {
    fn drop(&mut self) {
        let mut state = self.state.lock();
        state.reservations.retain(|entry| entry.id != self.id);
    }
}

#[derive(Debug)]
struct ReservationEntry {
    id: u64,
    path: Option<PathBuf>,
    bytes: u64,
}

#[derive(Debug)]
struct StorageState {
    cap_bytes: u64,
    policy: StorageCapPolicy,
    override_active: bool,
    next_reservation_id: u64,
    reservations: Vec<ReservationEntry>,
}

/// A counted clip file discovered while walking the library.
#[derive(Debug)]
struct ClipFile {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
}

/// Returns `true` when `path` is a normal visible `.mp4` / `.webm` clip file that counts
/// toward the storage cap (ignores hidden files and in-flight `.part` temporaries).
pub fn is_counted_clip_file(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_file() {
        return false;
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_counted_clip_name)
}

fn is_counted_clip_name(name: &str) -> bool {
    if name.starts_with('.') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".part")
        || lower.ends_with(".part.mp4")
        || lower.ends_with(".part.webm")
        || lower.contains(".part.")
    {
        return false;
    }
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("webm"))
}

/// Combined size in bytes of all counted clip files under `dir` (recursive).
/// Returns `0` when the directory does not exist or cannot be read.
pub fn measure_library_bytes(dir: &Path) -> u64 {
    collect_clip_files(dir)
        .into_iter()
        .fold(0u64, |total, clip| total.saturating_add(clip.size))
}

/// Paths of all counted clip files under `dir` (recursive), sorted oldest-first by modification
/// time (ties broken by path for determinism).
pub fn clip_paths_oldest_first(dir: &Path) -> Vec<PathBuf> {
    let mut clips = collect_clip_files(dir);
    clips.sort_by(compare_oldest_first);
    clips.into_iter().map(|clip| clip.path).collect()
}

fn compare_oldest_first(a: &ClipFile, b: &ClipFile) -> std::cmp::Ordering {
    a.modified
        .cmp(&b.modified)
        .then_with(|| a.path.cmp(&b.path))
}

fn collect_clip_files(dir: &Path) -> Vec<ClipFile> {
    let mut clips = Vec::new();
    collect_clip_files_recursive(dir, 0, &mut clips);
    clips
}

/// `true` for Windows reparse points (symlinks, junctions, mount points), which must not be
/// followed while measuring or discarding clips.
#[cfg(windows)]
fn entry_is_reparse_point(entry: &fs::DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    entry
        .metadata()
        .map(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
        .unwrap_or(false)
}

#[cfg(not(windows))]
fn entry_is_reparse_point(_entry: &fs::DirEntry) -> bool {
    false
}

fn collect_clip_files_recursive(dir: &Path, depth: usize, clips: &mut Vec<ClipFile>) {
    if depth > MAX_WALK_DEPTH {
        tracing::warn!(
            path = %dir.display(),
            "storage usage scan stopped at maximum directory depth"
        );
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            // A missing/unreadable clips folder is not an error: there is simply no usage.
            tracing::debug!(
                path = %dir.display(),
                error = %err,
                "could not scan clip storage directory"
            );
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            // Avoid following links out of the library and recursive link cycles.
            continue;
        }
        if file_type.is_dir() {
            if entry_is_reparse_point(&entry) {
                continue;
            }
            collect_clip_files_recursive(&path, depth + 1, clips);
        } else if file_type.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_counted_clip_name)
        {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            clips.push(ClipFile {
                path,
                size: metadata.len(),
                modified: metadata.modified().unwrap_or(UNIX_EPOCH),
            });
        }
    }
}

/// Clip library storage cap enforcer with session-scoped temporary override state and
/// cross-thread in-flight reservations.
#[derive(Debug)]
pub struct StorageManager {
    state: Arc<Mutex<StorageState>>,
}

impl StorageManager {
    /// Create a manager for `cap_bytes` (`0` disables the cap) and `policy`.
    pub fn new(cap_bytes: u64, policy: StorageCapPolicy) -> Self {
        Self {
            state: Arc::new(Mutex::new(StorageState {
                cap_bytes,
                policy,
                override_active: false,
                next_reservation_id: 0,
                reservations: Vec::new(),
            })),
        }
    }

    /// Configured cap in bytes (`0` = disabled).
    pub fn cap_bytes(&self) -> u64 {
        self.state.lock().cap_bytes
    }

    /// Configured policy applied when the cap would be exceeded.
    pub fn policy(&self) -> StorageCapPolicy {
        self.state.lock().policy
    }

    /// `true` while a session-scoped temporary override is active.
    pub fn override_active(&self) -> bool {
        self.state.lock().override_active
    }

    /// Sum of estimated bytes reserved by in-flight saves.
    pub fn reserved_bytes(&self) -> u64 {
        let state = self.state.lock();
        state
            .reservations
            .iter()
            .fold(0u64, |total, entry| total.saturating_add(entry.bytes))
    }

    /// Apply a new cap/policy without recreating the manager. A config change also clears a
    /// temporary session override so a lower cap is enforced immediately.
    ///
    /// Returns `true` when the cap or policy changed.
    pub fn apply_config(&self, cap_bytes: u64, policy: StorageCapPolicy) -> bool {
        let mut state = self.state.lock();
        if state.cap_bytes == cap_bytes && state.policy == policy {
            return false;
        }
        state.cap_bytes = cap_bytes;
        state.policy = policy;
        state.override_active = false;
        true
    }

    /// Temporarily lift the cap for the rest of the session (until
    /// [`StorageManager::clear_override`], a storage config change, or process exit). Used when
    /// the user picks "override the limit" at the ask-on-cap prompt.
    pub fn grant_temporary_override(&self) {
        self.state.lock().override_active = true;
    }

    /// Re-arm the cap after a temporary override.
    pub fn clear_override(&self) {
        self.state.lock().override_active = false;
    }

    /// Combined size in bytes of counted clip files under `dir`.
    pub fn measure_usage(&self, dir: &Path) -> u64 {
        measure_library_bytes(dir)
    }

    /// Evaluate the cap for a save of `incoming_bytes` into `dir`, enforcing the configured
    /// policy. For [`StorageCapPolicy::DiscardOldest`] this deletes oldest clips as needed
    /// (best-effort; failures are skipped) and reports what was removed.
    ///
    /// Successful saves return a [`StorageReservation`] that must be kept alive until the export
    /// completes so concurrent saves account for it.
    pub fn enforce_before_save(&self, dir: &Path, incoming_bytes: u64) -> StorageDecision {
        self.enforce_before_save_for_path(dir, incoming_bytes, None)
    }

    /// Same as [`StorageManager::enforce_before_save`], but protects `incoming_path` from being
    /// discarded (the incoming clip is never a deletion candidate).
    pub fn enforce_before_save_for_path(
        &self,
        dir: &Path,
        incoming_bytes: u64,
        incoming_path: Option<&Path>,
    ) -> StorageDecision {
        let mut state = self.state.lock();
        reconcile_reservations_locked(&mut state);

        let cap_bytes = state.cap_bytes;
        if cap_bytes == 0 || state.override_active || state.policy == StorageCapPolicy::Override {
            return StorageDecision::without_reservation(StorageEnforcement::Allowed);
        }

        let usage_bytes = measure_library_bytes(dir);
        let reserved_bytes = reserved_bytes_locked(&state);
        if fits_within_cap(usage_bytes, reserved_bytes, incoming_bytes, cap_bytes) {
            let reservation =
                reserve_locked(&self.state, &mut state, incoming_path, incoming_bytes);
            return StorageDecision {
                enforcement: StorageEnforcement::Allowed,
                reservation,
            };
        }

        match state.policy {
            StorageCapPolicy::Override => {
                StorageDecision::without_reservation(StorageEnforcement::Allowed)
            }
            StorageCapPolicy::Ask | StorageCapPolicy::Block => {
                StorageDecision::without_reservation(StorageEnforcement::CapReached {
                    usage_bytes,
                    cap_bytes,
                })
            }
            StorageCapPolicy::DiscardOldest => {
                // A clip larger than the entire cap can never fit; do not purge the library for
                // a save that will still be rejected.
                if incoming_bytes > cap_bytes {
                    tracing::warn!(
                        incoming_bytes,
                        cap_bytes,
                        "incoming clip exceeds the storage cap by itself; keeping existing clips"
                    );
                    return StorageDecision::without_reservation(StorageEnforcement::CapReached {
                        usage_bytes,
                        cap_bytes,
                    });
                }

                let plan = plan_discards(
                    dir,
                    incoming_bytes,
                    incoming_path,
                    &state,
                    usage_bytes,
                    reserved_bytes,
                    cap_bytes,
                );
                let Some(candidates) = plan else {
                    return StorageDecision::without_reservation(StorageEnforcement::CapReached {
                        usage_bytes,
                        cap_bytes,
                    });
                };

                let (deleted, freed_bytes) = delete_until_fits(
                    candidates,
                    usage_bytes,
                    reserved_bytes,
                    incoming_bytes,
                    cap_bytes,
                );
                let remaining_usage = measure_library_bytes(dir);
                if fits_within_cap(remaining_usage, reserved_bytes, incoming_bytes, cap_bytes) {
                    let reservation =
                        reserve_locked(&self.state, &mut state, incoming_path, incoming_bytes);
                    StorageDecision {
                        enforcement: StorageEnforcement::DiscardedOldest {
                            deleted,
                            freed_bytes,
                        },
                        reservation,
                    }
                } else {
                    tracing::warn!(
                        remaining_usage,
                        reserved_bytes,
                        incoming_bytes,
                        cap_bytes,
                        deleted = deleted.len(),
                        "could not free enough space for the incoming clip"
                    );
                    StorageDecision::without_reservation(StorageEnforcement::CapReached {
                        usage_bytes: remaining_usage,
                        cap_bytes,
                    })
                }
            }
        }
    }

    /// Delete oldest clips under `dir` (best-effort) until `usage + reserved + incoming_bytes`
    /// fits within the cap or no eligible clips remain. Returns `(deleted paths, freed bytes)`.
    ///
    /// The deletion set is planned before any file is removed; if the incoming clip alone is
    /// larger than the cap, no clips are deleted.
    pub fn discard_oldest_to_fit(&self, dir: &Path, incoming_bytes: u64) -> (Vec<PathBuf>, u64) {
        let mut state = self.state.lock();
        reconcile_reservations_locked(&mut state);

        let cap_bytes = state.cap_bytes;
        if cap_bytes == 0 || incoming_bytes > cap_bytes {
            return (Vec::new(), 0);
        }
        let usage_bytes = measure_library_bytes(dir);
        let reserved_bytes = reserved_bytes_locked(&state);
        if fits_within_cap(usage_bytes, reserved_bytes, incoming_bytes, cap_bytes) {
            return (Vec::new(), 0);
        }
        let plan = plan_discards(
            dir,
            incoming_bytes,
            None,
            &state,
            usage_bytes,
            reserved_bytes,
            cap_bytes,
        );
        let Some(candidates) = plan else {
            return (Vec::new(), 0);
        };
        delete_until_fits(
            candidates,
            usage_bytes,
            reserved_bytes,
            incoming_bytes,
            cap_bytes,
        )
    }
}

fn fits_within_cap(usage: u64, reserved: u64, incoming: u64, cap: u64) -> bool {
    usage.saturating_add(reserved).saturating_add(incoming) <= cap
}

fn reserved_bytes_locked(state: &StorageState) -> u64 {
    state
        .reservations
        .iter()
        .fold(0u64, |total, entry| total.saturating_add(entry.bytes))
}

/// Drop reservations whose final output file now exists on disk. The file is then part of the
/// measured usage, so keeping the reservation would count it twice.
fn reconcile_reservations_locked(state: &mut StorageState) {
    state
        .reservations
        .retain(|entry| entry.path.as_deref().is_none_or(|path| !path.is_file()));
}

fn reserve_locked(
    shared: &Arc<Mutex<StorageState>>,
    state: &mut StorageState,
    path: Option<&Path>,
    bytes: u64,
) -> Option<StorageReservation> {
    if bytes == 0 {
        return None;
    }
    let id = state.next_reservation_id;
    state.next_reservation_id = state.next_reservation_id.wrapping_add(1);
    state.reservations.push(ReservationEntry {
        id,
        path: path.map(Path::to_path_buf),
        bytes,
    });
    Some(StorageReservation {
        state: Arc::clone(shared),
        id,
        path: path.map(Path::to_path_buf),
        bytes,
    })
}

fn is_reserved(path: &Path, state: &StorageState) -> bool {
    state
        .reservations
        .iter()
        .any(|entry| entry.path.as_deref() == Some(path))
}

/// Collect clip deletion candidates (oldest first), excluding the incoming path and clips with
/// in-flight reservations. Returns `None` when even deleting every eligible clip would not free
/// enough space.
fn plan_discards(
    dir: &Path,
    incoming_bytes: u64,
    incoming_path: Option<&Path>,
    state: &StorageState,
    usage_bytes: u64,
    reserved_bytes: u64,
    cap_bytes: u64,
) -> Option<Vec<ClipFile>> {
    let mut candidates: Vec<ClipFile> = collect_clip_files(dir)
        .into_iter()
        .filter(|clip| Some(clip.path.as_path()) != incoming_path)
        .filter(|clip| !is_reserved(&clip.path, state))
        .collect();
    candidates.sort_by(compare_oldest_first);

    let deletable_bytes = candidates
        .iter()
        .fold(0u64, |total, clip| total.saturating_add(clip.size));
    if fits_within_cap(
        usage_bytes.saturating_sub(deletable_bytes),
        reserved_bytes,
        incoming_bytes,
        cap_bytes,
    ) {
        Some(candidates)
    } else {
        None
    }
}

/// Delete candidates (oldest first) until the incoming save fits, continuing past failures so a
/// locked/unreadable oldest clip does not block freeing space with newer ones. Returns
/// `(deleted paths, freed bytes)`.
fn delete_until_fits(
    candidates: Vec<ClipFile>,
    usage_bytes: u64,
    reserved_bytes: u64,
    incoming_bytes: u64,
    cap_bytes: u64,
) -> (Vec<PathBuf>, u64) {
    let mut projected_usage = usage_bytes;
    let mut deleted = Vec::new();
    let mut freed_bytes = 0u64;
    for clip in candidates {
        if fits_within_cap(projected_usage, reserved_bytes, incoming_bytes, cap_bytes) {
            break;
        }
        match fs::remove_file(&clip.path) {
            Ok(()) => {
                tracing::info!(
                    path = %clip.path.display(),
                    size_bytes = clip.size,
                    "discarded oldest clip to satisfy storage cap"
                );
                projected_usage = projected_usage.saturating_sub(clip.size);
                freed_bytes = freed_bytes.saturating_add(clip.size);
                deleted.push(clip.path);
            }
            Err(err) => {
                tracing::warn!(
                    path = %clip.path.display(),
                    error = %err,
                    "failed to discard oldest clip for storage cap; trying next"
                );
            }
        }
    }
    (deleted, freed_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Barrier;
    use std::time::Duration;

    fn write_clip(dir: &Path, name: &str, size: usize) -> PathBuf {
        let path = dir.join(name);
        let mut f = fs::File::create(&path).expect("create clip");
        f.write_all(&vec![0u8; size]).expect("write clip");
        path
    }

    fn set_mtime(path: &Path, secs_after_epoch: u64) {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open clip for mtime");
        file.set_times(
            fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(secs_after_epoch)),
        )
        .expect("set clip mtime");
    }

    #[test]
    fn counted_clip_files_skip_part_and_hidden_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_clip(dir.path(), "a.mp4", 100);
        write_clip(dir.path(), "b.webm", 100);
        write_clip(dir.path(), "c.mp4.part", 100);
        write_clip(dir.path(), "d.part.mp4", 100);
        write_clip(dir.path(), "e.compress.part.mp4", 100);
        write_clip(dir.path(), ".hidden.mp4", 100);
        write_clip(dir.path(), "notes.txt", 100);

        assert_eq!(measure_library_bytes(dir.path()), 200);
        assert_eq!(clip_paths_oldest_first(dir.path()).len(), 2);
    }

    #[test]
    fn usage_is_recursive_without_double_counting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("archive").join("2026");
        fs::create_dir_all(&nested).expect("nested dir");
        write_clip(dir.path(), "top.mp4", 100);
        write_clip(&dir.path().join("archive"), "middle.webm", 200);
        write_clip(&nested, "deep.mp4", 300);
        write_clip(&nested, "deep.mp4.part", 999);

        assert_eq!(measure_library_bytes(dir.path()), 600);
        assert_eq!(clip_paths_oldest_first(dir.path()).len(), 3);
    }

    #[test]
    fn missing_directory_measures_zero() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist");
        assert_eq!(measure_library_bytes(&missing), 0);
        assert!(clip_paths_oldest_first(&missing).is_empty());
    }

    #[test]
    fn cap_disabled_or_overridden_always_allows() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_clip(dir.path(), "a.mp4", 1_000);

        let disabled = StorageManager::new(0, StorageCapPolicy::Block);
        assert_eq!(
            disabled.enforce_before_save(dir.path(), 5_000).enforcement,
            StorageEnforcement::Allowed
        );

        let override_policy = StorageManager::new(1, StorageCapPolicy::Override);
        assert_eq!(
            override_policy
                .enforce_before_save(dir.path(), 5_000)
                .enforcement,
            StorageEnforcement::Allowed
        );

        let session_override = StorageManager::new(1, StorageCapPolicy::Block);
        session_override.grant_temporary_override();
        assert!(session_override.override_active());
        assert_eq!(
            session_override
                .enforce_before_save(dir.path(), 5_000)
                .enforcement,
            StorageEnforcement::Allowed
        );
        session_override.clear_override();
        assert!(!session_override.override_active());
    }

    #[test]
    fn block_and_ask_report_cap_reached_with_usage() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_clip(dir.path(), "a.mp4", 1_000);

        for policy in [StorageCapPolicy::Block, StorageCapPolicy::Ask] {
            let mgr = StorageManager::new(1_500, policy);
            assert_eq!(
                mgr.enforce_before_save(dir.path(), 100).enforcement,
                StorageEnforcement::Allowed,
                "fitting save must be allowed under {policy:?}"
            );
            assert_eq!(
                mgr.enforce_before_save(dir.path(), 1_000).enforcement,
                StorageEnforcement::CapReached {
                    usage_bytes: 1_000,
                    cap_bytes: 1_500,
                }
            );
        }
    }

    #[test]
    fn discard_oldest_deletes_only_the_needed_oldest_clips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = write_clip(dir.path(), "a.mp4", 300);
        let b = write_clip(dir.path(), "b.mp4", 300);
        let c = write_clip(dir.path(), "c.mp4", 300);
        set_mtime(&a, 1_000);
        set_mtime(&b, 2_000);
        set_mtime(&c, 3_000);

        let mgr = StorageManager::new(1_000, StorageCapPolicy::DiscardOldest);
        // usage 900 + incoming 400 > 1000 cap -> must free >= 300 -> deletes only a.
        match mgr.enforce_before_save(dir.path(), 400).enforcement {
            StorageEnforcement::DiscardedOldest {
                deleted,
                freed_bytes,
            } => {
                assert_eq!(deleted, vec![a.clone()]);
                assert_eq!(freed_bytes, 300);
            }
            other => panic!("expected DiscardedOldest, got {other:?}"),
        }
        assert!(!a.exists() && b.exists() && c.exists());
        assert_eq!(measure_library_bytes(dir.path()), 600);
    }

    #[test]
    fn discard_oldest_leaves_library_intact_when_incoming_alone_exceeds_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = write_clip(dir.path(), "a.mp4", 400);

        let mgr = StorageManager::new(1_000, StorageCapPolicy::DiscardOldest);
        // Incoming 1_500 alone exceeds the 1_000 cap; deleting a would not help.
        match mgr.enforce_before_save(dir.path(), 1_500).enforcement {
            StorageEnforcement::CapReached {
                usage_bytes,
                cap_bytes,
            } => {
                assert_eq!(cap_bytes, 1_000);
                assert_eq!(usage_bytes, 400);
            }
            other => panic!("expected CapReached, got {other:?}"),
        }
        assert!(a.exists(), "existing clips must survive an impossible save");
    }

    #[test]
    fn discard_oldest_never_deletes_the_incoming_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let incoming = write_clip(dir.path(), "incoming.mp4", 600);

        let mgr = StorageManager::new(1_000, StorageCapPolicy::DiscardOldest);
        let decision = mgr.enforce_before_save_for_path(dir.path(), 600, Some(incoming.as_path()));
        assert_eq!(
            decision.enforcement,
            StorageEnforcement::CapReached {
                usage_bytes: 600,
                cap_bytes: 1_000,
            }
        );
        assert!(incoming.exists());
    }

    #[test]
    fn reservations_prevent_two_concurrent_saves_from_both_passing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = Arc::new(StorageManager::new(1_000, StorageCapPolicy::Block));
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = std::sync::mpsc::channel();

        let mut handles = Vec::new();
        for _ in 0..2 {
            let mgr = Arc::clone(&mgr);
            let barrier = Arc::clone(&barrier);
            let tx = tx.clone();
            let dir_path = dir.path().to_path_buf();
            handles.push(std::thread::spawn(move || {
                let decision = mgr.enforce_before_save(&dir_path, 700);
                // Keep the reservation alive until the other thread has also checked.
                barrier.wait();
                tx.send(decision.enforcement).expect("send outcome");
                // Reservation drops here.
            }));
        }
        drop(tx);
        let outcomes: Vec<StorageEnforcement> = rx.iter().collect();
        for handle in handles {
            handle.join().expect("join");
        }

        assert_eq!(outcomes.len(), 2);
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| matches!(o, StorageEnforcement::Allowed))
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| matches!(o, StorageEnforcement::CapReached { .. }))
                .count(),
            1
        );
        assert_eq!(mgr.reserved_bytes(), 0);
    }

    #[test]
    fn reservation_release_allows_the_next_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = StorageManager::new(1_000, StorageCapPolicy::Block);

        let first = mgr.enforce_before_save(dir.path(), 700);
        assert_eq!(first.enforcement, StorageEnforcement::Allowed);
        assert_eq!(mgr.reserved_bytes(), 700);
        assert_eq!(
            mgr.enforce_before_save(dir.path(), 700).enforcement,
            StorageEnforcement::CapReached {
                usage_bytes: 0,
                cap_bytes: 1_000,
            }
        );
        drop(first.reservation);
        assert_eq!(mgr.reserved_bytes(), 0);
        assert_eq!(
            mgr.enforce_before_save(dir.path(), 700).enforcement,
            StorageEnforcement::Allowed
        );
    }

    #[test]
    fn apply_config_updates_cap_and_clears_session_override() {
        let mgr = StorageManager::new(1_000, StorageCapPolicy::Ask);
        mgr.grant_temporary_override();
        assert!(mgr.override_active());

        let changed = mgr.apply_config(2_000, StorageCapPolicy::DiscardOldest);
        assert!(changed);
        assert_eq!(mgr.cap_bytes(), 2_000);
        assert_eq!(mgr.policy(), StorageCapPolicy::DiscardOldest);
        assert!(!mgr.override_active(), "config change re-arms the cap");

        assert!(!mgr.apply_config(2_000, StorageCapPolicy::DiscardOldest));
    }

    #[test]
    fn discard_oldest_recurses_and_only_removes_counted_clips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join("archive");
        fs::create_dir_all(&archive).expect("archive dir");
        let old = write_clip(&archive, "old.mp4", 600);
        let part = write_clip(&archive, "old.mp4.part", 600);
        let newest = write_clip(dir.path(), "newest.mp4", 200);
        set_mtime(&old, 1_000);
        set_mtime(&part, 1_000);
        set_mtime(&newest, 3_000);

        let mgr = StorageManager::new(1_000, StorageCapPolicy::DiscardOldest);
        // usage 800 + incoming 400 > 1000 -> delete the 600-byte nested old clip only.
        match mgr.enforce_before_save(dir.path(), 400).enforcement {
            StorageEnforcement::DiscardedOldest { deleted, .. } => {
                assert_eq!(deleted, vec![old.clone()]);
            }
            other => panic!("expected DiscardedOldest, got {other:?}"),
        }
        assert!(!old.exists());
        assert!(
            part.exists(),
            "in-flight .part files are not counted or deleted"
        );
        assert!(newest.exists());
    }

    #[test]
    fn oldest_first_sort_uses_mtime_then_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = write_clip(dir.path(), "b.mp4", 100);
        let c = write_clip(dir.path(), "c.mp4", 100);
        let a = write_clip(dir.path(), "a.mp4", 100);
        set_mtime(&b, 1_000);
        set_mtime(&c, 3_000);
        set_mtime(&a, 2_000);

        let paths = clip_paths_oldest_first(dir.path());
        assert_eq!(paths, vec![b, a, c]);
    }
}
