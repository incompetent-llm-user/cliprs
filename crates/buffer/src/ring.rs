//! In-memory GOP-aligned replay ring buffer.
//!
//! All encoded video and audio packets live strictly in RAM via [`bytes::Bytes`]
//! (reference-counted zero-copy cloning on snapshot). Zero disk I/O is performed
//! during continuous buffering.

use std::collections::{BTreeMap, VecDeque};

use bytes::Bytes;
use cliprs_common::{
    AudioCodec, AudioTrackInfo, AudioTrackKind, BufferConfig, ClipError, EncodedAudioPacket,
    EncodedVideoPacket, MediaPacket, Result, VideoCodec,
};
use parking_lot::RwLock;

/// Per-packet storage accounting for the replay ring buffer.
///
/// The configured memory cap is a hard RAM ceiling, not a payload budget. The ring therefore
/// charges every retained packet for:
///
/// 1. its encoded payload (`data` and optional codec config),
/// 2. the `Bytes` allocation header and allocator rounding,
/// 3. its slot inside the owning `Vec` / `VecDeque` (charged by *capacity*, not length, so
///    geometric growth slack is included),
/// 4. cached codec parameter sets and the GOP queue itself.
///
/// All accounting flows through this module so `BufferStats::retained_bytes` and the eviction
/// checks cannot drift apart. `debug_assert_accounting` re-derives the totals in debug builds.
const VIDEO_PACKET_STRUCT_BYTES: usize = std::mem::size_of::<EncodedVideoPacket>();
const AUDIO_PACKET_STRUCT_BYTES: usize = std::mem::size_of::<EncodedAudioPacket>();

/// `bytes::Bytes` does not expose the underlying allocation size. Encoders in this workspace
/// emit exact-sized payloads, so charging a small header plus 16-byte allocator rounding is a
/// conservative model for the in-tree producers.
const BYTES_ALLOC_OVERHEAD_BYTES: usize = 32;
const BYTES_ALLOC_ALIGNMENT: usize = 16;

#[inline]
fn allocation_footprint(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let aligned = len.saturating_add(BYTES_ALLOC_ALIGNMENT - 1) & !(BYTES_ALLOC_ALIGNMENT - 1);
    aligned.saturating_add(BYTES_ALLOC_OVERHEAD_BYTES)
}

#[inline]
fn bytes_allocation_footprint(payload: &Bytes) -> usize {
    allocation_footprint(payload.len())
}

#[inline]
fn optional_bytes_allocation_footprint(payload: Option<&Bytes>) -> usize {
    payload.map_or(0, bytes_allocation_footprint)
}

/// Payload-only footprint of a retained video packet (payloads + allocation headers).
#[inline]
fn video_packet_payload_bytes(packet: &EncodedVideoPacket) -> usize {
    bytes_allocation_footprint(&packet.data).saturating_add(optional_bytes_allocation_footprint(
        packet.codec_config.as_ref(),
    ))
}

/// Payload-only footprint of a retained audio packet (payload + allocation header).
#[inline]
fn audio_packet_payload_bytes(packet: &EncodedAudioPacket) -> usize {
    bytes_allocation_footprint(&packet.data).saturating_add(optional_bytes_allocation_footprint(
        packet.audio_specific_config.as_ref(),
    ))
}

/// Total storage footprint of a GOP: payloads plus the *allocated capacity* of its packet
/// vector (including unused slots reserved by geometric growth).
fn gop_storage_bytes(payload_bytes: usize, packet_capacity: usize) -> usize {
    payload_bytes.saturating_add(packet_capacity.saturating_mul(VIDEO_PACKET_STRUCT_BYTES))
}

/// Policy applied when an incoming packet violates timestamp monotonicity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimestampPolicy {
    /// Advance regressed or duplicate timestamps monotonically forward while preserving
    /// decode order and B-frame `pts - dts` composition offsets.
    #[default]
    Clamp,
    /// Reject and drop packets whose DTS (video) or per-track PTS (audio) regresses or repeats.
    Reject,
}

/// Outcome of pushing a single media packet into [`ReplayRingBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    /// Packet was accepted as-is.
    Accepted,
    /// Packet was accepted after clamping a non-monotonic timestamp forward.
    TimestampAdjusted,
    /// Non-keyframe video packet was discarded because no IDR keyframe has arrived yet.
    DroppedPreKeyframe,
    /// Packet was discarded because it violated monotonicity under [`TimestampPolicy::Reject`].
    DroppedNonMonotonic,
    /// Audio packet arrived older than the current retained video window and was discarded.
    DroppedStaleAudio,
    /// Retaining this packet (or the GOP it belonged to) would exceed the hard memory cap even
    /// after evicting all lower-priority data, so it was dropped. Video buffering resumes at the
    /// next IDR keyframe; audio resumes with the next sample that fits.
    DroppedOverMemoryCap,
}

/// A single Group of Pictures (GOP) starting with an IDR keyframe.
#[derive(Debug, Clone)]
pub struct GopBucket {
    /// Presentation timestamp of the leading IDR keyframe in microseconds.
    pub start_pts_us: i64,
    /// Decode timestamp of the leading IDR keyframe in microseconds.
    pub start_dts_us: i64,
    /// Highest presentation timestamp among packets in this GOP.
    pub max_pts_us: i64,
    /// End timestamp of this GOP (`max(pts_us + duration_us)` across packets).
    pub end_pts_us: i64,
    /// Total accounted memory footprint of this GOP: payload allocations plus the allocated
    /// capacity of `packets` (not merely the in-use slots). This is the exact quantity evicted
    /// from the ring's running video-byte total.
    pub total_bytes: usize,
    /// Sum of payload allocation footprints for packets in this GOP.
    payload_bytes: usize,
    /// Encoded video packets in decode order; `packets[0].is_keyframe` is always `true`.
    pub packets: Vec<EncodedVideoPacket>,
}

impl GopBucket {
    fn new(keyframe: EncodedVideoPacket) -> Self {
        let start_pts_us = keyframe.pts_us;
        let start_dts_us = keyframe.dts_us;
        let end_pts_us = packet_end_pts_us(keyframe.pts_us, keyframe.duration_us);
        let payload_bytes = video_packet_payload_bytes(&keyframe);
        let packets = vec![keyframe];
        let total_bytes = gop_storage_bytes(payload_bytes, packets.capacity());
        Self {
            start_pts_us,
            start_dts_us,
            max_pts_us: start_pts_us,
            end_pts_us,
            total_bytes,
            payload_bytes,
            packets,
        }
    }

    /// Append a packet and return the exact increase in this GOP's accounted footprint.
    fn push(&mut self, packet: EncodedVideoPacket) -> usize {
        let end_pts = packet_end_pts_us(packet.pts_us, packet.duration_us);
        if packet.pts_us > self.max_pts_us {
            self.max_pts_us = packet.pts_us;
        }
        if end_pts > self.end_pts_us {
            self.end_pts_us = end_pts;
        }
        let before = self.total_bytes;
        self.payload_bytes = self
            .payload_bytes
            .saturating_add(video_packet_payload_bytes(&packet));
        self.packets.push(packet);
        self.total_bytes = gop_storage_bytes(self.payload_bytes, self.packets.capacity());
        self.total_bytes.saturating_sub(before)
    }
}

/// Snapshot of a single independent audio track extracted from [`ReplayRingBuffer`].
#[derive(Debug, Clone)]
pub struct AudioTrackSnapshot {
    pub track_id: u8,
    pub kind: AudioTrackKind,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u16,
    pub audio_specific_config: Option<Bytes>,
    /// Encoded audio packets with `pts_us` normalized relative to [`ClipSnapshot::origin_pts_us`].
    pub packets: Vec<EncodedAudioPacket>,
}

impl AudioTrackSnapshot {
    /// Total encoded payload size in bytes across this track's packets.
    pub fn total_payload_bytes(&self) -> usize {
        self.packets.iter().map(EncodedAudioPacket::byte_len).sum()
    }

    /// Build [`AudioTrackInfo`] metadata describing this track.
    pub fn to_track_info(&self) -> AudioTrackInfo {
        AudioTrackInfo {
            track_id: self.track_id,
            kind: self.kind,
            codec: self.codec,
            sample_rate: self.sample_rate,
            channels: self.channels,
            label: self.kind.label().to_string(),
        }
    }
}

/// Point-in-time, keyframe-aligned snapshot of buffered video and multi-track audio packets.
///
/// Payloads share underlying `Bytes` allocations via atomic refcounts, making snapshotting
/// cheap enough to run without stalling live capture or encoding.
#[derive(Debug, Clone)]
pub struct ClipSnapshot {
    /// Original stream timestamp (microseconds) mapped to `0` in normalized packet timestamps.
    pub origin_pts_us: i64,
    /// Original presentation timestamp (microseconds) of the leading IDR keyframe.
    pub start_pts_us: i64,
    /// Total buffered clip duration in microseconds.
    pub duration_us: u64,
    /// Video codec of `video_packets`.
    pub video_codec: VideoCodec,
    /// Encoded video width in pixels.
    pub width: u32,
    /// Encoded video height in pixels.
    pub height: u32,
    /// Optional cached codec parameter sets (Annex-B SPS/PPS/VPS or ISO BMFF avcC/hvcC).
    pub video_codec_config: Option<Bytes>,
    /// Video packets starting on an IDR keyframe (`video_packets[0].is_keyframe == true`),
    /// with `pts_us` and `dts_us` normalized relative to `origin_pts_us`.
    pub video_packets: Vec<EncodedVideoPacket>,
    /// Independent audio tracks present in the snapshot, ordered by `track_id`.
    pub audio_tracks: Vec<AudioTrackSnapshot>,
    /// Optional game or application tag associated with the clip.
    pub game_tag: Option<String>,
}

impl ClipSnapshot {
    /// Total clip duration in seconds.
    pub fn duration_secs(&self) -> f64 {
        self.duration_us as f64 / 1_000_000.0
    }

    /// Total encoded payload size in bytes across video and all audio tracks.
    pub fn total_payload_bytes(&self) -> usize {
        let video_bytes: usize = self
            .video_packets
            .iter()
            .map(EncodedVideoPacket::byte_len)
            .sum();
        let audio_bytes: usize = self
            .audio_tracks
            .iter()
            .map(AudioTrackSnapshot::total_payload_bytes)
            .sum();
        video_bytes.saturating_add(audio_bytes)
    }

    /// Number of IDR keyframes (GOPs) present in this snapshot.
    pub fn gop_count(&self) -> usize {
        self.video_packets.iter().filter(|p| p.is_keyframe).count()
    }

    /// Build [`AudioTrackInfo`] descriptors for all audio tracks in this snapshot.
    pub fn audio_track_infos(&self) -> Vec<AudioTrackInfo> {
        self.audio_tracks
            .iter()
            .map(AudioTrackSnapshot::to_track_info)
            .collect()
    }

    /// Returns `true` if the snapshot contains no video packets.
    pub fn is_empty(&self) -> bool {
        self.video_packets.is_empty()
    }
}

/// Live diagnostic counters and occupancy stats for [`ReplayRingBuffer`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BufferStats {
    pub video_packets: usize,
    pub audio_packets: usize,
    pub gop_count: usize,
    /// Total accounted memory footprint (payload allocations, packet-vector capacity, GOP queue,
    /// and cached codec configs) currently retained; this is the quantity the configured memory
    /// cap strictly bounds.
    pub retained_bytes: usize,
    /// Accounted video footprint (payloads + packet-vector capacity).
    pub video_bytes: usize,
    /// Accounted audio footprint (payloads + per-track ring-buffer capacity).
    pub audio_bytes: usize,
    /// Highest `retained_bytes` observed after cap enforcement during this buffer session.
    pub peak_retained_bytes: usize,
    /// Effective hard ceiling in bytes (`config.max_memory_bytes()` or explicit override).
    pub max_memory_bytes: usize,
    pub buffered_duration_us: u64,
    pub evicted_gops: u64,
    pub evicted_audio_packets: u64,
    pub dropped_pre_keyframe: u64,
    pub dropped_over_memory_cap: u64,
    pub non_monotonic_video_packets: u64,
    pub non_monotonic_audio_packets: u64,
    pub dropped_non_monotonic: u64,
    pub audio_tracks_present: Vec<u8>,
}

#[derive(Debug, Default)]
struct AudioTrackState {
    packets: VecDeque<EncodedAudioPacket>,
    /// Sum of payload allocation footprints for packets in `packets`.
    payload_bytes: usize,
    last_pts_us: Option<i64>,
    last_duration_us: u64,
    latest_config: Option<Bytes>,
}

#[derive(Debug, Default)]
struct RingState {
    gops: VecDeque<GopBucket>,
    audio_tracks: BTreeMap<u8, AudioTrackState>,
    video_packets: usize,
    video_bytes: usize,
    audio_packets: usize,
    audio_bytes: usize,
    last_video_dts_us: Option<i64>,
    last_video_duration_us: u64,
    latest_video_codec_config: Option<Bytes>,
    peak_retained_bytes: usize,
    evicted_gops: u64,
    evicted_audio_packets: u64,
    dropped_pre_keyframe: u64,
    dropped_over_memory_cap: u64,
    non_monotonic_video_packets: u64,
    non_monotonic_audio_packets: u64,
    dropped_non_monotonic: u64,
}

impl RingState {
    /// Conservative fixed overhead for one entry in the audio-track `BTreeMap` (map node
    /// bookkeeping plus the `AudioTrackState` fields). The growable `VecDeque` capacity is
    /// accounted separately and exactly.
    const AUDIO_TRACK_MAP_OVERHEAD_BYTES: usize = std::mem::size_of::<(u8, AudioTrackState)>() + 64;

    /// Total retained footprint. This is the single quantity the hard memory cap bounds.
    ///
    /// Cached parameter sets are charged in addition to per-packet copies even though they are
    /// refcounted `Bytes` clones that may share one allocation. That can only over-count, never
    /// under-count, which is the safe direction for a hard ceiling.
    fn retained_bytes(&self) -> usize {
        self.video_bytes
            .saturating_add(self.audio_bytes)
            .saturating_add(
                self.gops
                    .capacity()
                    .saturating_mul(std::mem::size_of::<GopBucket>()),
            )
            .saturating_add(optional_bytes_allocation_footprint(
                self.latest_video_codec_config.as_ref(),
            ))
            .saturating_add(
                self.audio_tracks
                    .values()
                    .map(|track| optional_bytes_allocation_footprint(track.latest_config.as_ref()))
                    .sum::<usize>(),
            )
            .saturating_add(
                self.audio_tracks
                    .len()
                    .saturating_mul(Self::AUDIO_TRACK_MAP_OVERHEAD_BYTES),
            )
    }

    fn buffered_duration_us(&self) -> u64 {
        let (Some(first), Some(last)) = (self.gops.front(), self.gops.back()) else {
            return 0;
        };
        let span = i128::from(last.end_pts_us) - i128::from(first.start_pts_us);
        if span <= 0 {
            0
        } else {
            u64::try_from(span).unwrap_or(u64::MAX)
        }
    }

    fn note_peak_retained(&mut self) {
        let retained = self.retained_bytes();
        if retained > self.peak_retained_bytes {
            self.peak_retained_bytes = retained;
        }
    }

    /// Re-derive the running byte counters from the retained data structures. Debug builds call
    /// this after every mutation so any future accounting change that forgets to update a counter
    /// fails loudly instead of silently drifting the cap.
    #[cfg(debug_assertions)]
    fn debug_assert_accounting(&self) {
        let video: usize = self.gops.iter().map(|gop| gop.total_bytes).sum();
        debug_assert_eq!(
            video, self.video_bytes,
            "video byte accounting drifted from retained GOPs"
        );

        let audio: usize = self
            .audio_tracks
            .values()
            .map(|track| {
                track.payload_bytes.saturating_add(
                    track
                        .packets
                        .capacity()
                        .saturating_mul(AUDIO_PACKET_STRUCT_BYTES),
                )
            })
            .sum();
        debug_assert_eq!(
            audio, self.audio_bytes,
            "audio byte accounting drifted from retained packets"
        );
    }

    fn evict_oldest_gop(&mut self) -> bool {
        let Some(evicted) = self.gops.pop_front() else {
            return false;
        };
        self.video_bytes = self.video_bytes.saturating_sub(evicted.total_bytes);
        self.video_packets = self.video_packets.saturating_sub(evicted.packets.len());
        self.evicted_gops = self.evicted_gops.saturating_add(1);

        if let Some(new_front) = self.gops.front() {
            self.prune_audio_before(new_front.start_pts_us);
        }
        true
    }

    fn prune_audio_before(&mut self, cutoff_pts_us: i64) {
        let mut removed_bytes = 0usize;
        let mut removed_packets = 0usize;
        for track in self.audio_tracks.values_mut() {
            while track
                .packets
                .front()
                .is_some_and(|front| front.pts_us < cutoff_pts_us)
            {
                if let Some(removed) = track.packets.pop_front() {
                    let payload = audio_packet_payload_bytes(&removed);
                    track.payload_bytes = track.payload_bytes.saturating_sub(payload);
                    removed_bytes = removed_bytes.saturating_add(payload);
                    removed_packets = removed_packets.saturating_add(1);
                }
            }
        }
        self.audio_bytes = self.audio_bytes.saturating_sub(removed_bytes);
        self.audio_packets = self.audio_packets.saturating_sub(removed_packets);
        self.evicted_audio_packets = self
            .evicted_audio_packets
            .saturating_add(removed_packets as u64);
    }

    /// Evict the single oldest audio packet across all tracks (by `pts_us`).
    fn evict_oldest_audio_packet(&mut self) -> bool {
        let oldest_track_id = self
            .audio_tracks
            .iter()
            .filter_map(|(&id, track)| track.packets.front().map(|pkt| (pkt.pts_us, id)))
            .min_by_key(|&(pts, id)| (pts, id))
            .map(|(_, id)| id);

        let Some(track_id) = oldest_track_id else {
            return false;
        };
        let mut removed_payload = None;
        if let Some(track) = self.audio_tracks.get_mut(&track_id) {
            if let Some(removed) = track.packets.pop_front() {
                let payload = audio_packet_payload_bytes(&removed);
                track.payload_bytes = track.payload_bytes.saturating_sub(payload);
                removed_payload = Some(payload);
            }
        }
        let Some(payload) = removed_payload else {
            return false;
        };
        self.audio_bytes = self.audio_bytes.saturating_sub(payload);
        self.audio_packets = self.audio_packets.saturating_sub(1);
        self.evicted_audio_packets = self.evicted_audio_packets.saturating_add(1);
        true
    }

    fn enforce_duration_window(&mut self, retention_window_us: u64) {
        if let Some(last_gop) = self.gops.back() {
            let latest_end = i128::from(last_gop.end_pts_us);
            let target_span = i128::from(retention_window_us);

            while self.gops.len() > 1 {
                let next_start = i128::from(self.gops[1].start_pts_us);
                if latest_end - next_start >= target_span {
                    self.evict_oldest_gop();
                } else {
                    break;
                }
            }
        } else {
            // No video keyframes yet: keep pre-keyframe audio bounded to the retention window.
            let latest_audio_end = self
                .audio_tracks
                .values()
                .filter_map(|t| t.packets.back())
                .map(|p| packet_end_pts_us(p.pts_us, p.duration_us))
                .max();
            if let Some(latest_end) = latest_audio_end {
                let cutoff = i128::from(latest_end) - i128::from(retention_window_us);
                let cutoff_i64 = cutoff.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
                self.prune_audio_before(cutoff_i64);
            }
        }
    }

    /// Release auxiliary allocations (empty `VecDeque`s, cached parameter sets, and empty track
    /// entries) when the fixed overhead alone keeps the ring over budget. At normal caps this is
    /// a no-op; at tiny/adversarial caps it lets the ring reach a true zero-byte state.
    fn trim_auxiliary_memory(&mut self, max_memory_bytes: usize) {
        if self.retained_bytes() <= max_memory_bytes {
            return;
        }
        if self.gops.is_empty() {
            self.gops.shrink_to_fit();
        }
        let mut released_audio_slots = 0usize;
        for track in self.audio_tracks.values_mut() {
            if track.packets.is_empty() {
                released_audio_slots = released_audio_slots.saturating_add(
                    track
                        .packets
                        .capacity()
                        .saturating_mul(AUDIO_PACKET_STRUCT_BYTES),
                );
                track.payload_bytes = 0;
                track.packets.shrink_to_fit();
            }
        }
        self.audio_bytes = self.audio_bytes.saturating_sub(released_audio_slots);
        if self.retained_bytes() <= max_memory_bytes {
            return;
        }
        if self.latest_video_codec_config.is_some() {
            self.latest_video_codec_config = None;
        }
        for track in self.audio_tracks.values_mut() {
            track.latest_config = None;
        }
        if self.retained_bytes() <= max_memory_bytes {
            return;
        }
        if self.audio_packets == 0 {
            self.audio_tracks.clear();
        }
        if self.gops.is_empty() {
            self.gops = VecDeque::new();
        }
    }

    /// Strictly enforce the memory cap so `retained_bytes() <= max_memory_bytes` holds whenever
    /// this returns.
    ///
    /// Eviction priority: (1) oldest complete GOPs while more than one GOP remains, (2) oldest
    /// audio packets (fine-grained) so a single active GOP is not destroyed by audio pressure,
    /// (3) the last remaining GOP when it alone still exceeds the cap. Step 3 closes the escape
    /// hatch where a single GOP could grow without bound (a full keyframe interval of bitrate, or
    /// indefinitely if IDRs stop arriving); the buffer then refills cleanly from the next IDR.
    ///
    /// Excess packet-vector capacity, empty audio deques, cached codec configs, and empty track
    /// entries are trimmed as a final step so even a cap smaller than the auxiliary overhead is
    /// honored.
    fn enforce_memory_cap(&mut self, max_memory_bytes: usize) {
        // 1. Evict oldest complete GOPs (and audio older than the new earliest IDR).
        while self.retained_bytes() > max_memory_bytes && self.gops.len() > 1 {
            if !self.evict_oldest_gop() {
                break;
            }
        }
        // 2. With at most one GOP left, evict oldest audio first so audio pressure never
        //    destroys the sole active video GOP.
        while self.retained_bytes() > max_memory_bytes && self.audio_packets > 0 {
            if !self.evict_oldest_audio_packet() {
                break;
            }
        }
        // 3. Strict bound: a single GOP whose own footprint exceeds the cap is dropped.
        while self.retained_bytes() > max_memory_bytes && !self.gops.is_empty() {
            let gop_bytes = self.gops.back().map_or(0, |gop| gop.total_bytes);
            if !self.evict_oldest_gop() {
                break;
            }
            tracing::warn!(
                gop_bytes,
                cap_bytes = max_memory_bytes,
                "dropped replay GOP that cannot fit within the memory cap; waiting for next IDR"
            );
        }
        // 4. Trim auxiliary allocations that cannot be reduced by evicting packets.
        self.trim_auxiliary_memory(max_memory_bytes);

        self.note_peak_retained();
        #[cfg(debug_assertions)]
        self.debug_assert_accounting();
    }
}

/// Thread-safe, zero-disk-write, GOP-aligned in-memory replay ring buffer.
///
/// Uses [`parking_lot::RwLock`] so concurrent snapshot operations acquire a short shared
/// read lock (performing only `Bytes::clone` reference count increments) while packet
/// ingestion runs in amortized O(1) time.
pub struct ReplayRingBuffer {
    config: BufferConfig,
    max_memory_bytes: usize,
    timestamp_policy: TimestampPolicy,
    state: RwLock<RingState>,
}

impl std::fmt::Debug for ReplayRingBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplayRingBuffer")
            .field("config", &self.config)
            .field("max_memory_bytes", &self.max_memory_bytes)
            .field("timestamp_policy", &self.timestamp_policy)
            .field("stats", &self.stats())
            .finish()
    }
}

impl ReplayRingBuffer {
    /// Create a new ring buffer enforcing `config.duration_secs` and `config.max_memory_bytes()`.
    pub fn new(config: BufferConfig) -> Self {
        let max_bytes = config.max_memory_bytes();
        Self::with_options(config, max_bytes, TimestampPolicy::default())
    }

    /// Create a new ring buffer with an explicit byte-level memory cap (useful for testing
    /// or tight custom memory budgets).
    pub fn with_max_memory_bytes(config: BufferConfig, max_memory_bytes: usize) -> Self {
        Self::with_options(config, max_memory_bytes, TimestampPolicy::default())
    }

    /// Create a new ring buffer with an explicit [`TimestampPolicy`].
    pub fn with_policy(config: BufferConfig, timestamp_policy: TimestampPolicy) -> Self {
        let max_bytes = config.max_memory_bytes();
        Self::with_options(config, max_bytes, timestamp_policy)
    }

    /// Create a new ring buffer with full control over byte cap and monotonicity policy.
    pub fn with_options(
        config: BufferConfig,
        max_memory_bytes: usize,
        timestamp_policy: TimestampPolicy,
    ) -> Self {
        Self {
            config,
            max_memory_bytes,
            timestamp_policy,
            state: RwLock::new(RingState::default()),
        }
    }

    /// Return the buffer's configuration.
    pub fn config(&self) -> &BufferConfig {
        &self.config
    }

    /// Return the effective hard memory ceiling in bytes.
    pub fn max_memory_bytes(&self) -> usize {
        self.max_memory_bytes
    }

    /// Return the active timestamp monotonicity policy.
    pub fn timestamp_policy(&self) -> TimestampPolicy {
        self.timestamp_policy
    }

    fn retention_window_us(&self) -> u64 {
        u64::from(
            self.config
                .duration_secs
                .saturating_add(self.config.pre_roll_margin_secs),
        )
        .saturating_mul(1_000_000)
    }

    /// Push either a video or audio packet into the ring buffer.
    pub fn push(&self, packet: MediaPacket) -> PushOutcome {
        match packet {
            MediaPacket::Video(video) => self.push_video(video),
            MediaPacket::Audio(audio) => self.push_audio(audio),
        }
    }

    /// Push an encoded video packet into the ring buffer.
    ///
    /// Leading non-keyframe packets received before the very first IDR keyframe are discarded
    /// so every retained buffer state and snapshot starts cleanly on a decodable IDR frame.
    pub fn push_video(&self, packet: EncodedVideoPacket) -> PushOutcome {
        let mut state = self.state.write();
        self.push_video_state(&mut state, packet, self.max_memory_bytes)
    }

    /// Push a batch of encoded video packets (typically one encoder output burst) while counting
    /// the not-yet-ingested members as in-flight bytes.
    ///
    /// The encoder owns this batch's payloads before the ring can see them, so simply enforcing
    /// the cap packet-by-packet would allow `retained + remaining_batch` to exceed the configured
    /// ceiling. This method reserves the whole batch up front, tightens the effective cap while
    /// members remain, and releases the reservation once the batch is consumed. If the batch
    /// alone cannot fit, its packets are refused predictably instead of overrunning the cap.
    pub fn push_video_batch(&self, packets: Vec<EncodedVideoPacket>) -> Vec<PushOutcome> {
        if packets.is_empty() {
            return Vec::new();
        }
        // The caller's Vec allocation stays alive for the whole batch, so reserve both its
        // struct slots and all payload bytes until each packet has been moved into the ring.
        let struct_bytes = packets.capacity().saturating_mul(VIDEO_PACKET_STRUCT_BYTES);
        let payload_bytes: usize = packets.iter().map(video_packet_payload_bytes).sum();
        let mut remaining_in_flight = struct_bytes.saturating_add(payload_bytes);

        let mut state = self.state.write();
        state.enforce_memory_cap(self.max_memory_bytes.saturating_sub(remaining_in_flight));

        let mut outcomes = Vec::with_capacity(packets.len());
        for packet in packets {
            remaining_in_flight =
                remaining_in_flight.saturating_sub(video_packet_payload_bytes(&packet));
            let effective_cap = self.max_memory_bytes.saturating_sub(remaining_in_flight);
            outcomes.push(self.push_video_state(&mut state, packet, effective_cap));
        }

        // The batch Vec has been dropped; release its reservation and restore the full cap.
        state.enforce_memory_cap(self.max_memory_bytes);
        outcomes
    }

    fn push_video_state(
        &self,
        state: &mut RingState,
        mut packet: EncodedVideoPacket,
        max_memory_bytes: usize,
    ) -> PushOutcome {
        let pending_codec_config = packet
            .codec_config
            .as_ref()
            .filter(|cfg| !cfg.is_empty())
            .cloned();

        if state.gops.is_empty() && !packet.is_keyframe {
            state.dropped_pre_keyframe = state.dropped_pre_keyframe.saturating_add(1);
            return PushOutcome::DroppedPreKeyframe;
        }

        let mut adjusted = false;
        if let Some(last_dts) = state.last_video_dts_us {
            if packet.dts_us <= last_dts {
                state.non_monotonic_video_packets =
                    state.non_monotonic_video_packets.saturating_add(1);
                match self.timestamp_policy {
                    TimestampPolicy::Reject => {
                        state.dropped_non_monotonic = state.dropped_non_monotonic.saturating_add(1);
                        return PushOutcome::DroppedNonMonotonic;
                    }
                    TimestampPolicy::Clamp => {
                        let cto = i128::from(packet.pts_us) - i128::from(packet.dts_us);
                        let step = state.last_video_duration_us.max(packet.duration_us).max(1);
                        let new_dts = last_dts.saturating_add(i64::try_from(step).unwrap_or(1));
                        let new_pts = (i128::from(new_dts) + cto)
                            .clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                            as i64;
                        packet.dts_us = new_dts;
                        packet.pts_us = new_pts;
                        adjusted = true;
                    }
                }
            }
        }

        // Ensure consecutive GOP start PTS timestamps are also monotonically increasing.
        if packet.is_keyframe {
            if let Some(prev_start_pts) = state.gops.back().map(|g| g.start_pts_us) {
                if packet.pts_us <= prev_start_pts {
                    if !adjusted {
                        state.non_monotonic_video_packets =
                            state.non_monotonic_video_packets.saturating_add(1);
                    }
                    match self.timestamp_policy {
                        TimestampPolicy::Reject => {
                            state.dropped_non_monotonic =
                                state.dropped_non_monotonic.saturating_add(1);
                            return PushOutcome::DroppedNonMonotonic;
                        }
                        TimestampPolicy::Clamp => {
                            let min_pts = prev_start_pts.saturating_add(1);
                            packet.pts_us = packet.dts_us.max(min_pts);
                            adjusted = true;
                        }
                    }
                }
            }
        }

        state.last_video_dts_us = Some(packet.dts_us);
        if packet.duration_us > 0 {
            state.last_video_duration_us = packet.duration_us;
        }

        // Refuse an individual sample that cannot fit under the cap even in an otherwise empty
        // buffer. A keyframe also needs at least one GOP slot. This is the predictable-
        // degradation path for one oversized keyframe: it is never retained and does not evict
        // an otherwise usable older GOP, and the next (smaller) IDR restarts the GOP cleanly.
        let payload_bytes = video_packet_payload_bytes(&packet);
        let minimum_footprint = if packet.is_keyframe {
            payload_bytes.saturating_add(VIDEO_PACKET_STRUCT_BYTES)
        } else {
            payload_bytes
        };
        if minimum_footprint > max_memory_bytes {
            state.dropped_over_memory_cap = state.dropped_over_memory_cap.saturating_add(1);
            tracing::warn!(
                payload_bytes,
                cap_bytes = max_memory_bytes,
                keyframe = packet.is_keyframe,
                "dropped video sample that alone exceeds the replay memory cap"
            );
            return PushOutcome::DroppedOverMemoryCap;
        }

        let was_empty = state.gops.is_empty();
        let mut retained_this_packet = false;
        if packet.is_keyframe {
            let start_pts = packet.pts_us;
            let start_dts = packet.dts_us;
            state.gops.push_back(GopBucket::new(packet));
            if let Some(gop) = state.gops.back() {
                state.video_bytes = state.video_bytes.saturating_add(gop.total_bytes);
            }
            if was_empty {
                // Prune any pre-keyframe audio that precedes the first video IDR.
                state.prune_audio_before(start_pts);
            }
            state.video_packets = state.video_packets.saturating_add(1);
            state.enforce_duration_window(self.retention_window_us());
            state.enforce_memory_cap(max_memory_bytes);
            retained_this_packet = state
                .gops
                .back()
                .is_some_and(|gop| gop.start_dts_us == start_dts);
        } else {
            let previous_len = state.gops.back().map_or(0, |gop| gop.packets.len());
            let added = state
                .gops
                .back_mut()
                .map(|current_gop| current_gop.push(packet));
            if let Some(added) = added {
                state.video_bytes = state.video_bytes.saturating_add(added);
                state.video_packets = state.video_packets.saturating_add(1);
                state.enforce_duration_window(self.retention_window_us());
                state.enforce_memory_cap(max_memory_bytes);
                retained_this_packet = state
                    .gops
                    .back()
                    .is_some_and(|gop| gop.packets.len() > previous_len);
            }
        }

        if !retained_this_packet {
            state.dropped_over_memory_cap = state.dropped_over_memory_cap.saturating_add(1);
            tracing::warn!(
                payload_bytes,
                cap_bytes = max_memory_bytes,
                "dropped video GOP that cannot fit within the replay memory cap; waiting for next IDR"
            );
            return PushOutcome::DroppedOverMemoryCap;
        }

        if let Some(cfg) = pending_codec_config {
            // Cached parameter sets are retained outside any packet, so only publish this one if
            // it still fits after packet-level enforcement (otherwise the next stats call could
            // observe the ring above its cap).
            let old = optional_bytes_allocation_footprint(state.latest_video_codec_config.as_ref());
            let new = bytes_allocation_footprint(&cfg);
            let projected = state
                .retained_bytes()
                .saturating_sub(old)
                .saturating_add(new);
            if projected <= max_memory_bytes {
                state.latest_video_codec_config = Some(cfg);
                state.note_peak_retained();
            }
        }

        if adjusted {
            PushOutcome::TimestampAdjusted
        } else {
            PushOutcome::Accepted
        }
    }

    /// Push an encoded audio packet for a specific `track_id` into the ring buffer.
    pub fn push_audio(&self, mut packet: EncodedAudioPacket) -> PushOutcome {
        let mut state = self.state.write();

        let track_id = packet.track_id;
        let earliest_video_pts = state.gops.front().map(|g| g.start_pts_us);
        let pending_audio_config = packet
            .audio_specific_config
            .as_ref()
            .filter(|asc| !asc.is_empty())
            .cloned();

        let (last_pts_opt, last_dur) = state
            .audio_tracks
            .get(&track_id)
            .map_or((None, 0), |track| {
                (track.last_pts_us, track.last_duration_us)
            });

        let mut adjusted = false;
        if let Some(last_pts) = last_pts_opt {
            if packet.pts_us <= last_pts {
                state.non_monotonic_audio_packets =
                    state.non_monotonic_audio_packets.saturating_add(1);
                match self.timestamp_policy {
                    TimestampPolicy::Reject => {
                        state.dropped_non_monotonic = state.dropped_non_monotonic.saturating_add(1);
                        return PushOutcome::DroppedNonMonotonic;
                    }
                    TimestampPolicy::Clamp => {
                        let step = last_dur.max(packet.duration_us).max(1);
                        packet.pts_us = last_pts.saturating_add(i64::try_from(step).unwrap_or(1));
                        adjusted = true;
                    }
                }
            }
        }

        // Discard audio packets older than the earliest retained video IDR keyframe.
        if let Some(min_video_pts) = earliest_video_pts {
            if packet.pts_us < min_video_pts {
                state.evicted_audio_packets = state.evicted_audio_packets.saturating_add(1);
                return PushOutcome::DroppedStaleAudio;
            }
        }

        let payload_bytes = audio_packet_payload_bytes(&packet);
        if payload_bytes > self.max_memory_bytes {
            state.dropped_over_memory_cap = state.dropped_over_memory_cap.saturating_add(1);
            tracing::warn!(
                payload_bytes,
                cap_bytes = self.max_memory_bytes,
                track_id,
                "dropped audio sample that alone exceeds the replay memory cap"
            );
            return PushOutcome::DroppedOverMemoryCap;
        }

        let pkt_pts = packet.pts_us;
        let pkt_dur = packet.duration_us;
        let (old_capacity, new_capacity) = {
            let track_mut = state.audio_tracks.entry(track_id).or_default();
            track_mut.last_pts_us = Some(pkt_pts);
            if pkt_dur > 0 {
                track_mut.last_duration_us = pkt_dur;
            }
            let old_capacity = track_mut.packets.capacity();
            track_mut.packets.push_back(packet);
            track_mut.payload_bytes = track_mut.payload_bytes.saturating_add(payload_bytes);
            (old_capacity, track_mut.packets.capacity())
        };

        let slot_delta = new_capacity
            .saturating_sub(old_capacity)
            .saturating_mul(AUDIO_PACKET_STRUCT_BYTES);
        state.audio_packets = state.audio_packets.saturating_add(1);
        state.audio_bytes = state
            .audio_bytes
            .saturating_add(payload_bytes)
            .saturating_add(slot_delta);

        if state.gops.is_empty() {
            state.enforce_duration_window(self.retention_window_us());
        }
        state.enforce_memory_cap(self.max_memory_bytes);

        let retained_this_packet = state
            .audio_tracks
            .get(&track_id)
            .and_then(|track| track.packets.back())
            .is_some_and(|retained| retained.pts_us == pkt_pts);
        if !retained_this_packet {
            state.dropped_over_memory_cap = state.dropped_over_memory_cap.saturating_add(1);
            tracing::debug!(
                payload_bytes,
                cap_bytes = self.max_memory_bytes,
                track_id,
                "dropped audio sample under replay memory-cap pressure"
            );
            return PushOutcome::DroppedOverMemoryCap;
        }

        if let Some(asc) = pending_audio_config {
            let old = state.audio_tracks.get(&track_id).map_or(0, |track| {
                optional_bytes_allocation_footprint(track.latest_config.as_ref())
            });
            let new = bytes_allocation_footprint(&asc);
            let projected = state
                .retained_bytes()
                .saturating_sub(old)
                .saturating_add(new);
            if projected <= self.max_memory_bytes {
                if let Some(track) = state.audio_tracks.get_mut(&track_id) {
                    track.latest_config = Some(asc);
                }
                state.note_peak_retained();
            }
        }

        if adjusted {
            PushOutcome::TimestampAdjusted
        } else {
            PushOutcome::Accepted
        }
    }

    /// Take a keyframe-aligned snapshot covering the last `duration_secs` seconds (or
    /// `config.duration_secs` when `None`).
    ///
    /// Selects the latest IDR keyframe at or before `latest_end_pts - window_us` so the full
    /// requested window is covered whenever available, otherwise starts from the earliest
    /// retained IDR keyframe.
    pub fn snapshot(&self, duration_secs: Option<u32>) -> Result<ClipSnapshot> {
        self.snapshot_with_tag(duration_secs, None)
    }

    /// Take a keyframe-aligned snapshot with an optional game/application metadata tag.
    pub fn snapshot_with_tag(
        &self,
        duration_secs: Option<u32>,
        game_tag: Option<String>,
    ) -> Result<ClipSnapshot> {
        let target_secs = duration_secs.unwrap_or(self.config.duration_secs);
        if target_secs == 0 {
            return Err(ClipError::InvalidArgument(
                "snapshot duration_secs must be >= 1".to_string(),
            ));
        }

        let state = self.state.read();
        let Some(last_gop) = state.gops.back() else {
            return Err(ClipError::Buffer(
                "cannot snapshot empty ring buffer: no video keyframes buffered yet".to_string(),
            ));
        };

        let latest_end_pts_us = last_gop.end_pts_us;
        let window_us = i128::from(target_secs) * 1_000_000;
        let target_start_pts = i128::from(latest_end_pts_us) - window_us;

        // Pick the latest IDR at or before `latest_end_pts - window_us`, falling back to
        // the earliest IDR currently retained in the buffer.
        let start_gop_idx = state
            .gops
            .iter()
            .rposition(|gop| i128::from(gop.start_pts_us) <= target_start_pts)
            .unwrap_or(0);

        let start_gop = &state.gops[start_gop_idx];
        let start_pts_us = start_gop.start_pts_us;
        let origin_pts_us = start_gop.start_dts_us.min(start_gop.start_pts_us);

        let first_pkt = &start_gop.packets[0];
        let video_codec = first_pkt.codec;
        let width = first_pkt.width;
        let height = first_pkt.height;

        let total_video_pkts: usize = state
            .gops
            .iter()
            .skip(start_gop_idx)
            .map(|g| g.packets.len())
            .sum();
        let mut video_packets = Vec::with_capacity(total_video_pkts);
        let mut snapshot_video_config: Option<Bytes> = None;

        for gop in state.gops.iter().skip(start_gop_idx) {
            for pkt in &gop.packets {
                if snapshot_video_config.is_none() {
                    if let Some(ref cfg) = pkt.codec_config {
                        if !cfg.is_empty() {
                            snapshot_video_config = Some(cfg.clone());
                        }
                    }
                }
                let mut cloned = pkt.clone();
                cloned.pts_us = cloned.pts_us.saturating_sub(origin_pts_us);
                cloned.dts_us = cloned.dts_us.saturating_sub(origin_pts_us);
                video_packets.push(cloned);
            }
        }

        if snapshot_video_config.is_none() {
            snapshot_video_config = state.latest_video_codec_config.clone();
        }
        if let Some(ref cfg) = snapshot_video_config {
            if let Some(first_video) = video_packets.first_mut() {
                if first_video.codec_config.is_none() {
                    first_video.codec_config = Some(cfg.clone());
                }
            }
        }

        let mut audio_tracks = Vec::with_capacity(state.audio_tracks.len());
        for (&track_id, track) in &state.audio_tracks {
            // Find first packet with pts_us >= start_pts_us (monotonic per track).
            let start_idx = track
                .packets
                .partition_point(|pkt| pkt.pts_us < start_pts_us);
            if start_idx >= track.packets.len() {
                continue;
            }

            let first_audio = &track.packets[start_idx];
            let mut packets = Vec::with_capacity(track.packets.len() - start_idx);
            let mut track_asc: Option<Bytes> = None;

            for pkt in track.packets.iter().skip(start_idx) {
                if track_asc.is_none() {
                    if let Some(ref asc) = pkt.audio_specific_config {
                        if !asc.is_empty() {
                            track_asc = Some(asc.clone());
                        }
                    }
                }
                let mut cloned = pkt.clone();
                cloned.pts_us = cloned.pts_us.saturating_sub(origin_pts_us);
                packets.push(cloned);
            }

            if track_asc.is_none() {
                track_asc = track.latest_config.clone();
            }

            audio_tracks.push(AudioTrackSnapshot {
                track_id,
                kind: first_audio.kind,
                codec: first_audio.codec,
                sample_rate: first_audio.sample_rate,
                channels: first_audio.channels,
                audio_specific_config: track_asc,
                packets,
            });
        }

        let duration_span = i128::from(latest_end_pts_us) - i128::from(start_pts_us);
        let duration_us = if duration_span <= 0 {
            0
        } else {
            u64::try_from(duration_span).unwrap_or(u64::MAX)
        };

        Ok(ClipSnapshot {
            origin_pts_us,
            start_pts_us,
            duration_us,
            video_codec,
            width,
            height,
            video_codec_config: snapshot_video_config,
            video_packets,
            audio_tracks,
            game_tag,
        })
    }

    /// Return current occupancy and diagnostic counters.
    pub fn stats(&self) -> BufferStats {
        let state = self.state.read();
        let audio_tracks_present = state
            .audio_tracks
            .iter()
            .filter_map(|(&id, track)| (!track.packets.is_empty()).then_some(id))
            .collect();

        BufferStats {
            video_packets: state.video_packets,
            audio_packets: state.audio_packets,
            gop_count: state.gops.len(),
            retained_bytes: state.retained_bytes(),
            video_bytes: state.video_bytes,
            audio_bytes: state.audio_bytes,
            peak_retained_bytes: state.peak_retained_bytes,
            max_memory_bytes: self.max_memory_bytes,
            buffered_duration_us: state.buffered_duration_us(),
            evicted_gops: state.evicted_gops,
            evicted_audio_packets: state.evicted_audio_packets,
            dropped_pre_keyframe: state.dropped_pre_keyframe,
            dropped_over_memory_cap: state.dropped_over_memory_cap,
            non_monotonic_video_packets: state.non_monotonic_video_packets,
            non_monotonic_audio_packets: state.non_monotonic_audio_packets,
            dropped_non_monotonic: state.dropped_non_monotonic,
            audio_tracks_present,
        }
    }

    /// Current accounted retained bytes. Convenience for callers that only need the total.
    pub fn retained_bytes(&self) -> usize {
        self.state.read().retained_bytes()
    }

    /// Clear all retained GOPs, audio packets, and timestamp tracking state.
    ///
    /// Also releases the `VecDeque` heap capacity back to the allocator so a stopped
    /// pipeline does not keep the session's high-water-mark allocations alive at idle.
    /// Lifetime diagnostic counters (evictions/drops) are preserved across clears; the
    /// session peak is reset because the retained set is empty again.
    pub fn clear(&self) {
        let mut state = self.state.write();
        state.gops.clear();
        state.gops.shrink_to_fit();
        for track in state.audio_tracks.values_mut() {
            track.packets.clear();
            track.packets.shrink_to_fit();
            track.payload_bytes = 0;
        }
        state.audio_tracks.clear();
        state.video_packets = 0;
        state.video_bytes = 0;
        state.audio_packets = 0;
        state.audio_bytes = 0;
        state.last_video_dts_us = None;
        state.last_video_duration_us = 0;
        state.latest_video_codec_config = None;
        state.peak_retained_bytes = 0;
        #[cfg(debug_assertions)]
        state.debug_assert_accounting();
    }
}

fn packet_end_pts_us(pts_us: i64, duration_us: u64) -> i64 {
    let dur = i64::try_from(duration_us).unwrap_or(i64::MAX);
    pts_us.saturating_add(dur)
}
