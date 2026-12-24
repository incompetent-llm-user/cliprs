//! Clip library storage cap enforcement.
//!
//! Measures the combined size of recorded clips in the output directory and enforces the
//! configured [`StorageConfig`] cap before a new clip save is dispatched, applying the
//! configured [`StorageCapPolicy`]:
//!
//! - [`StorageCapPolicy::DiscardOldest`] deletes the oldest clips until the new clip fits.
//! - [`StorageCapPolicy::Block`] and [`StorageCapPolicy::Ask`] report
//!   [`StorageEnforcement::CapReached`] so the caller can reject the save or prompt the user.
//! - [`StorageCapPolicy::Override`] and a session-scoped temporary override
//!   ([`StorageManager::grant_temporary_override`]) bypass the cap.
//!
//! Only normal visible `.mp4` / `.webm` clip files count toward the cap; hidden files and
//! in-flight `.part` temporaries are ignored.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use cliprs_common::StorageCapPolicy;

/// Outcome of [`StorageManager::enforce_before_save`].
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

/// Returns `true` when `path` is a normal visible `.mp4` / `.webm` clip file that counts
/// toward the storage cap (ignores hidden files and in-flight `.part` temporaries).
pub fn is_counted_clip_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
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
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("webm"))
}

/// Combined size in bytes of all counted clip files directly inside `dir`.
/// Returns `0` when the directory does not exist or cannot be read.
pub fn measure_library_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| is_counted_clip_file(p))
        .filter_map(|p| fs::metadata(&p).ok().map(|m| m.len()))
        .fold(0u64, u64::saturating_add)
}

/// Paths of all counted clip files in `dir`, sorted oldest-first by modification time
/// (ties broken by path for determinism).
pub fn clip_paths_oldest_first(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| is_counted_clip_file(p))
        .collect();
    paths.sort_by(|a, b| {
        let ma = fs::metadata(a)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mb = fs::metadata(b)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        ma.cmp(&mb).then_with(|| a.cmp(b))
    });
    paths
}

/// Clip library storage cap enforcer with session-scoped temporary override state.
#[derive(Debug)]
pub struct StorageManager {
    cap_bytes: u64,
    policy: StorageCapPolicy,
    override_active: AtomicBool,
}

impl StorageManager {
    /// Create a manager for `cap_bytes` (`0` disables the cap) and `policy`.
    pub fn new(cap_bytes: u64, policy: StorageCapPolicy) -> Self {
        Self {
            cap_bytes,
            policy,
            override_active: AtomicBool::new(false),
        }
    }

    /// Configured cap in bytes (`0` = disabled).
    pub fn cap_bytes(&self) -> u64 {
        self.cap_bytes
    }

    /// Configured policy applied when the cap would be exceeded.
    pub fn policy(&self) -> StorageCapPolicy {
        self.policy
    }

    /// `true` while a session-scoped temporary override is active.
    pub fn override_active(&self) -> bool {
        self.override_active.load(Ordering::Acquire)
    }

    /// Temporarily lift the cap for the rest of the session (until
    /// [`StorageManager::clear_override`] or process exit). Used when the user picks
    /// "override the limit" at the ask-on-cap prompt.
    pub fn grant_temporary_override(&self) {
        self.override_active.store(true, Ordering::SeqCst);
    }

    /// Re-arm the cap after a temporary override.
    pub fn clear_override(&self) {
        self.override_active.store(false, Ordering::SeqCst);
    }

    /// Combined size in bytes of counted clip files in `dir`.
    pub fn measure_usage(&self, dir: &Path) -> u64 {
        measure_library_bytes(dir)
    }

    /// Evaluate the cap for a save of `incoming_bytes` into `dir`, enforcing the configured
    /// policy. For [`StorageCapPolicy::DiscardOldest`] this deletes oldest clips as needed
    /// (best-effort; failures are skipped) and reports what was removed.
    pub fn enforce_before_save(&self, dir: &Path, incoming_bytes: u64) -> StorageEnforcement {
        if self.cap_bytes == 0
            || self.override_active()
            || self.policy == StorageCapPolicy::Override
        {
            return StorageEnforcement::Allowed;
        }

        let usage_bytes = measure_library_bytes(dir);
        if usage_bytes.saturating_add(incoming_bytes) <= self.cap_bytes {
            return StorageEnforcement::Allowed;
        }

        match self.policy {
            StorageCapPolicy::Override => StorageEnforcement::Allowed,
            StorageCapPolicy::DiscardOldest => {
                let (deleted, freed_bytes) = self.discard_oldest_to_fit(dir, incoming_bytes);
                let remaining = usage_bytes.saturating_sub(freed_bytes);
                if remaining.saturating_add(incoming_bytes) <= self.cap_bytes {
                    StorageEnforcement::DiscardedOldest {
                        deleted,
                        freed_bytes,
                    }
                } else {
                    // Could not free enough (e.g. the incoming clip alone exceeds the cap).
                    StorageEnforcement::CapReached {
                        usage_bytes: remaining,
                        cap_bytes: self.cap_bytes,
                    }
                }
            }
            StorageCapPolicy::Ask | StorageCapPolicy::Block => StorageEnforcement::CapReached {
                usage_bytes,
                cap_bytes: self.cap_bytes,
            },
        }
    }

    /// Delete oldest clips in `dir` (best-effort) until `usage - freed + incoming_bytes`
    /// fits within the cap or no counted clips remain. Returns `(deleted paths, freed bytes)`.
    pub fn discard_oldest_to_fit(&self, dir: &Path, incoming_bytes: u64) -> (Vec<PathBuf>, u64) {
        if self.cap_bytes == 0 {
            return (Vec::new(), 0);
        }
        let mut deleted = Vec::new();
        let mut freed_bytes: u64 = 0;
        let mut usage = measure_library_bytes(dir);

        while usage.saturating_add(incoming_bytes) > self.cap_bytes {
            let Some(oldest) = clip_paths_oldest_first(dir).into_iter().next() else {
                break;
            };
            let size = fs::metadata(&oldest).map(|m| m.len()).unwrap_or(0);
            match fs::remove_file(&oldest) {
                Ok(()) => {
                    tracing::info!(
                        path = %oldest.display(),
                        size_bytes = size,
                        "discarded oldest clip to satisfy storage cap"
                    );
                    deleted.push(oldest);
                    freed_bytes = freed_bytes.saturating_add(size);
                    usage = usage.saturating_sub(size);
                }
                Err(err) => {
                    tracing::warn!(
                        path = %oldest.display(),
                        error = %err,
                        "failed to discard oldest clip for storage cap; skipping"
                    );
                    // Avoid an infinite loop on undeletable files: stop trying.
                    break;
                }
            }
        }
        (deleted, freed_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_clip(dir: &Path, name: &str, size: usize) -> PathBuf {
        let path = dir.join(name);
        let mut f = fs::File::create(&path).expect("create clip");
        f.write_all(&vec![0u8; size]).expect("write clip");
        path
    }

    #[test]
    fn counted_clip_files_skip_part_and_hidden_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_clip(dir.path(), "a.mp4", 100);
        write_clip(dir.path(), "b.webm", 100);
        write_clip(dir.path(), "c.mp4.part", 100);
        write_clip(dir.path(), "d.part.mp4", 100);
        write_clip(dir.path(), ".hidden.mp4", 100);
        write_clip(dir.path(), "notes.txt", 100);

        assert_eq!(measure_library_bytes(dir.path()), 200);
        assert_eq!(clip_paths_oldest_first(dir.path()).len(), 2);
    }

    #[test]
    fn cap_disabled_or_overridden_always_allows() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_clip(dir.path(), "a.mp4", 1_000);

        let disabled = StorageManager::new(0, StorageCapPolicy::Block);
        assert_eq!(
            disabled.enforce_before_save(dir.path(), 5_000),
            StorageEnforcement::Allowed
        );

        let override_policy = StorageManager::new(1, StorageCapPolicy::Override);
        assert_eq!(
            override_policy.enforce_before_save(dir.path(), 5_000),
            StorageEnforcement::Allowed
        );

        let session_override = StorageManager::new(1, StorageCapPolicy::Block);
        session_override.grant_temporary_override();
        assert!(session_override.override_active());
        assert_eq!(
            session_override.enforce_before_save(dir.path(), 5_000),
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
                mgr.enforce_before_save(dir.path(), 100),
                StorageEnforcement::Allowed,
                "fitting save must be allowed under {policy:?}"
            );
            assert_eq!(
                mgr.enforce_before_save(dir.path(), 1_000),
                StorageEnforcement::CapReached {
                    usage_bytes: 1_000,
                    cap_bytes: 1_500,
                }
            );
        }
    }

    #[test]
    fn discard_oldest_deletes_oldest_until_save_fits() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Created in order a, b, c; `clip_paths_oldest_first` orders by mtime ascending with
        // path-name tie-break, so deletion order is deterministically a, then b, then c.
        let a = write_clip(dir.path(), "a.mp4", 400);
        let b = write_clip(dir.path(), "b.mp4", 400);
        let c = write_clip(dir.path(), "c.mp4", 400);

        let mgr = StorageManager::new(1_000, StorageCapPolicy::DiscardOldest);
        // usage 1200 + incoming 300 > 1000 cap -> must free >= 500 -> deletes a (400) and b (400).
        match mgr.enforce_before_save(dir.path(), 300) {
            StorageEnforcement::DiscardedOldest {
                deleted,
                freed_bytes,
            } => {
                assert_eq!(deleted, vec![a.clone(), b.clone()]);
                assert_eq!(freed_bytes, 800);
            }
            other => panic!("expected DiscardedOldest, got {other:?}"),
        }
        assert!(!a.exists() && !b.exists() && c.exists());
        assert_eq!(measure_library_bytes(dir.path()), 400);
    }

    #[test]
    fn discard_oldest_reports_cap_reached_when_incoming_alone_exceeds_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_clip(dir.path(), "a.mp4", 400);

        let mgr = StorageManager::new(1_000, StorageCapPolicy::DiscardOldest);
        // Incoming 1_500 alone exceeds the 1_000 cap even after deleting everything.
        match mgr.enforce_before_save(dir.path(), 1_500) {
            StorageEnforcement::CapReached {
                usage_bytes,
                cap_bytes,
            } => {
                assert_eq!(cap_bytes, 1_000);
                assert_eq!(usage_bytes, 0, "all clips should have been discarded");
            }
            other => panic!("expected CapReached, got {other:?}"),
        }
    }
}
