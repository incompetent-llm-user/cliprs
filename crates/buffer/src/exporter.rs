//! Asynchronous background MP4 clip exporter.
//!
//! Spawns a single lightweight background thread (`cliprs-muxer`) listening on a
//! `crossbeam_channel` so hotkey clip saves return immediately without blocking or
//! dropping live video/audio frames.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use cliprs_common::{ClipError, ClipMetadata, Result};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use parking_lot::Mutex;

use crate::mp4_muxer::{write_mp4_to_file, MuxStats};
use crate::ring::ClipSnapshot;
use crate::webm_muxer::write_webm_to_file;

/// Default bounded export queue depth so rapid save presses never grow RAM unboundedly.
pub const DEFAULT_EXPORT_QUEUE_CAPACITY: usize = 16;

/// Default cap on the total payload bytes pinned by queued + in-flight export snapshots
/// (256 MiB). Snapshots share `Bytes` allocations with the ring buffer via refcounts, so
/// evicted ring memory stays alive while a snapshot references it; bounding the in-flight
/// byte total keeps those pinned allocations from accumulating without limit when the user
/// mashes the save hotkey.
pub const DEFAULT_EXPORT_MAX_INFLIGHT_BYTES: usize = 256 * 1024 * 1024;

static NEXT_CLIP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Completion summary returned once a clip finishes muxing to disk.
#[derive(Debug, Clone)]
pub struct ExportReport {
    /// Final `.mp4` path written atomically to disk.
    pub output_path: PathBuf,
    /// Low-level ISO BMFF mux statistics.
    pub mux_stats: MuxStats,
    /// Structured metadata ready for clip library indexing or sidecar persistence.
    pub metadata: ClipMetadata,
    /// Wall-clock duration spent muxing and flushing the file.
    pub elapsed: Duration,
}

/// Wire message accepted by the background `cliprs-muxer` worker thread.
pub type ExportJob = (ClipSnapshot, PathBuf, Option<Sender<Result<ExportReport>>>);

/// Background MP4 clip exporter backed by a single dedicated `cliprs-muxer` OS thread.
pub struct ClipExporter {
    tx: Mutex<Option<Sender<ExportJob>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    /// Payload bytes currently pinned by queued + in-flight snapshots.
    inflight_bytes: Arc<AtomicUsize>,
    /// Maximum total payload bytes allowed across queued + in-flight snapshots.
    max_inflight_bytes: usize,
}

impl std::fmt::Debug for ClipExporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipExporter")
            .field("pending_jobs", &self.pending_jobs())
            .field("inflight_bytes", &self.inflight_bytes())
            .field("max_inflight_bytes", &self.max_inflight_bytes)
            .finish()
    }
}

impl ClipExporter {
    /// Spawn a new async clip exporter with [`DEFAULT_EXPORT_QUEUE_CAPACITY`] and
    /// [`DEFAULT_EXPORT_MAX_INFLIGHT_BYTES`].
    pub fn new() -> Result<Self> {
        Self::with_limits(
            DEFAULT_EXPORT_QUEUE_CAPACITY,
            DEFAULT_EXPORT_MAX_INFLIGHT_BYTES,
        )
    }

    /// Spawn a new async clip exporter with an explicit bounded channel capacity and the
    /// default in-flight byte budget.
    pub fn with_capacity(capacity: usize) -> Result<Self> {
        Self::with_limits(capacity, DEFAULT_EXPORT_MAX_INFLIGHT_BYTES)
    }

    /// Spawn a new async clip exporter with explicit queue capacity and an explicit cap on
    /// total payload bytes pinned by queued + in-flight snapshots.
    pub fn with_limits(capacity: usize, max_inflight_bytes: usize) -> Result<Self> {
        let cap = capacity.max(1);
        let (tx, rx) = bounded::<ExportJob>(cap);

        let inflight_bytes = Arc::new(AtomicUsize::new(0));
        let worker_inflight = Arc::clone(&inflight_bytes);

        let handle = thread::Builder::new()
            .name("cliprs-muxer".to_string())
            .spawn(move || run_muxer_loop(rx, worker_inflight))
            .map_err(|err| {
                ClipError::Muxer(format!("failed to spawn cliprs-muxer thread: {err}"))
            })?;

        Ok(Self {
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(handle)),
            inflight_bytes,
            max_inflight_bytes,
        })
    }

    /// Enqueue a snapshot for asynchronous muxing without blocking the caller, returning a
    /// one-shot [`Receiver`] that yields the [`ExportReport`] once disk I/O finishes.
    pub fn export_async(
        &self,
        snapshot: ClipSnapshot,
        output_path: PathBuf,
    ) -> Result<Receiver<Result<ExportReport>>> {
        let (reply_tx, reply_rx) = bounded(1);
        self.submit(snapshot, output_path, Some(reply_tx))?;
        Ok(reply_rx)
    }

    /// Enqueue `(snapshot, output_path, reply)` non-blockingly onto the `cliprs-muxer` thread.
    ///
    /// Rejects the job when either the queue is full or the snapshot's payload bytes would
    /// push the total in-flight pinned bytes over `max_inflight_bytes`, so snapshot-pinned
    /// `Bytes` allocations (which keep evicted ring memory alive via refcounts) stay bounded.
    pub fn submit(
        &self,
        snapshot: ClipSnapshot,
        output_path: PathBuf,
        reply: Option<Sender<Result<ExportReport>>>,
    ) -> Result<()> {
        let guard = self.tx.lock();
        let Some(ref tx) = *guard else {
            return Err(ClipError::ChannelClosed(
                "clip exporter has been shut down".to_string(),
            ));
        };

        let job_bytes = snapshot.total_payload_bytes();
        let budget = self.max_inflight_bytes;
        // Atomically reserve the job's bytes so concurrent submitters cannot both pass the
        // check. A single job is always admitted when nothing else is in flight (cur == 0) so
        // one oversized snapshot can never deadlock the queue; concurrent jobs are bounded by
        // the budget.
        let reserved = self.inflight_bytes.fetch_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |cur| {
                let next = cur.saturating_add(job_bytes);
                (cur == 0 || next <= budget).then_some(next)
            },
        );
        if reserved.is_err() {
            let inflight = self.inflight_bytes.load(Ordering::Acquire);
            return Err(ClipError::Buffer(format!(
                "clip export byte budget exhausted ({inflight} + {job_bytes} > {budget} bytes in flight); wait for an in-flight save to finish"
            )));
        }

        if let Err(err) = tx.try_send((snapshot, output_path, reply)) {
            self.inflight_bytes.fetch_sub(job_bytes, Ordering::AcqRel);
            return Err(match err {
                TrySendError::Full(_) => ClipError::Buffer(
                    "clip export queue is full; wait for an in-flight save to finish".to_string(),
                ),
                TrySendError::Disconnected(_) => {
                    ClipError::ChannelClosed("cliprs-muxer worker thread disconnected".to_string())
                }
            });
        }
        Ok(())
    }

    /// Number of queued clip export jobs awaiting muxing.
    pub fn pending_jobs(&self) -> usize {
        self.tx.lock().as_ref().map_or(0, Sender::len)
    }

    /// Total payload bytes currently pinned by queued + in-flight export snapshots.
    pub fn inflight_bytes(&self) -> usize {
        self.inflight_bytes.load(Ordering::Acquire)
    }

    /// Close the submission queue, wait for all already-queued clips to finish writing,
    /// and join the background `cliprs-muxer` thread.
    pub fn shutdown(self) -> Result<()> {
        self.close_and_join()
    }

    fn close_and_join(&self) -> Result<()> {
        // Drop sender first so the worker drains remaining queued jobs and exits cleanly.
        self.tx.lock().take();
        if let Some(handle) = self.worker.lock().take() {
            handle
                .join()
                .map_err(|_| ClipError::Muxer("cliprs-muxer worker thread panicked".to_string()))?;
        }
        Ok(())
    }
}

impl Drop for ClipExporter {
    fn drop(&mut self) {
        let _ = self.close_and_join();
    }
}

/// Build structured [`ClipMetadata`] from a completed clip export.
pub fn build_clip_metadata(
    snapshot: &ClipSnapshot,
    output_path: &Path,
    mux_stats: &MuxStats,
    created_at_utc: DateTime<Utc>,
) -> ClipMetadata {
    let seq = NEXT_CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!("clip-{}-{seq}", created_at_utc.format("%Y%m%dT%H%M%S%.3fZ"));
    let filename = output_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("{id}.mp4"));

    ClipMetadata {
        id,
        path: output_path.to_path_buf(),
        filename,
        created_at_utc,
        duration_secs: mux_stats.duration_us as f64 / 1_000_000.0,
        width: snapshot.width,
        height: snapshot.height,
        size_bytes: mux_stats.bytes_written,
        game_tag: snapshot.game_tag.clone(),
        audio_tracks: snapshot.audio_track_infos(),
        thumbnail_path: None,
    }
}

fn run_muxer_loop(rx: Receiver<ExportJob>, inflight_bytes: Arc<AtomicUsize>) {
    while let Ok((snapshot, output_path, reply)) = rx.recv() {
        let job_bytes = snapshot.total_payload_bytes();
        let started = Instant::now();
        let created_at = Utc::now();
        let use_webm = snapshot.video_codec.is_webm()
            || output_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("webm"));
        let mux_res = if use_webm {
            write_webm_to_file(&snapshot, &output_path)
        } else {
            write_mp4_to_file(&snapshot, &output_path)
        };
        let outcome = mux_res.map(|mux_stats| {
            let elapsed = started.elapsed();
            let metadata = build_clip_metadata(&snapshot, &output_path, &mux_stats, created_at);
            tracing::info!(
                path = %output_path.display(),
                container = if use_webm { "webm" } else { "mp4" },
                bytes = mux_stats.bytes_written,
                video_samples = mux_stats.video_samples,
                audio_tracks = mux_stats.audio_tracks,
                elapsed_ms = elapsed.as_millis() as u64,
                "exported replay clip"
            );
            ExportReport {
                output_path: output_path.clone(),
                mux_stats,
                metadata,
                elapsed,
            }
        });

        if let Err(ref err) = outcome {
            tracing::error!(
                path = %output_path.display(),
                error = %err,
                "failed to export replay clip"
            );
        }

        if let Some(reply_tx) = reply {
            let _ = reply_tx.send(outcome);
        }

        // Release the snapshot's pinned payload bytes once the job finishes (success or error).
        inflight_bytes.fetch_sub(job_bytes, Ordering::AcqRel);
    }
}
