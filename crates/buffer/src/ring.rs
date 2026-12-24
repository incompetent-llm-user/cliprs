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

/// Per-packet struct overhead counted against the memory cap on top of payload bytes.
///
/// The cap is meant to bound actual RAM, not just payload: every retained packet also owns
/// its `EncodedVideoPacket`/`EncodedAudioPacket` struct inside a `Vec`/`VecDeque`. Counting
/// `size_of` per packet keeps the enforced total honest without walking allocations.
/// Remaining uncounted slack (Vec capacity doubling, allocator bookkeeping, and `Bytes`
/// refcount headers shared with snapshots) is small relative to payload and documented here.
const VIDEO_PACKET_OVERHEAD_BYTES: usize = std::mem::size_of::<EncodedVideoPacket>();
const AUDIO_PACKET_OVERHEAD_BYTES: usize = std::mem::size_of::<EncodedAudioPacket>();

/// Total memory footprint of a retained video packet: payload plus struct overhead.
fn video_packet_footprint(packet: &EncodedVideoPacket) -> usize {
    packet.byte_len().saturating_add(VIDEO_PACKET_OVERHEAD_BYTES)
}

/// Total memory footprint of a retained audio packet: payload plus struct overhead.
fn audio_packet_footprint(packet: &EncodedAudioPacket) -> usize {
    packet.byte_len().saturating_add(AUDIO_PACKET_OVERHEAD_BYTES)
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
    /// Total memory footprint (payload + per-packet struct overhead) of this GOP's packets,
    /// as counted against the ring buffer's memory cap.
    pub total_bytes: usize,
    /// Encoded video packets in decode order; `packets[0].is_keyframe` is always `true`.
    pub packets: Vec<EncodedVideoPacket>,
}

impl GopBucket {
    fn new(keyframe: EncodedVideoPacket) -> Self {
        let start_pts_us = keyframe.pts_us;
        let start_dts_us = keyframe.dts_us;
        let end_pts_us = packet_end_pts_us(keyframe.pts_us, keyframe.duration_us);
        let total_bytes = video_packet_footprint(&keyframe);
        Self {
            start_pts_us,
            start_dts_us,
            max_pts_us: start_pts_us,
            end_pts_us,
            total_bytes,
            packets: vec![keyframe],
        }
    }

    fn push(&mut self, packet: EncodedVideoPacket) {
        let end_pts = packet_end_pts_us(packet.pts_us, packet.duration_us);
        if packet.pts_us > self.max_pts_us {
            self.max_pts_us = packet.pts_us;
        }
        if end_pts > self.end_pts_us {
            self.end_pts_us = end_pts;
        }
        self.total_bytes = self.total_bytes.saturating_add(video_packet_footprint(&packet));
        self.packets.push(packet);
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
    /// Total accounted memory footprint (payload + per-packet struct overhead) currently
    /// retained; this is the quantity the configured memory cap strictly bounds.
    pub retained_bytes: usize,
    pub buffered_duration_us: u64,
    pub evicted_gops: u64,
    pub evicted_audio_packets: u64,
    pub dropped_pre_keyframe: u64,
    pub non_monotonic_video_packets: u64,
    pub non_monotonic_audio_packets: u64,
    pub dropped_non_monotonic: u64,
    pub audio_tracks_present: Vec<u8>,
}

#[derive(Debug, Default)]
struct AudioTrackState {
    packets: VecDeque<EncodedAudioPacket>,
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
    evicted_gops: u64,
    evicted_audio_packets: u64,
    dropped_pre_keyframe: u64,
    non_monotonic_video_packets: u64,
    non_monotonic_audio_packets: u64,
    dropped_non_monotonic: u64,
}

impl RingState {
    fn retained_bytes(&self) -> usize {
        self.video_bytes.saturating_add(self.audio_bytes)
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
        for track in self.audio_tracks.values_mut() {
            while track
                .packets
                .front()
                .is_some_and(|front| front.pts_us < cutoff_pts_us)
            {
                if let Some(removed) = track.packets.pop_front() {
                    self.audio_bytes =
                        self.audio_bytes.saturating_sub(audio_packet_footprint(&removed));
                    self.audio_packets = self.audio_packets.saturating_sub(1);
                    self.evicted_audio_packets = self.evicted_audio_packets.saturating_add(1);
                }
            }
        }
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
        if let Some(track) = self.audio_tracks.get_mut(&track_id) {
            if let Some(removed) = track.packets.pop_front() {
                self.audio_bytes =
                    self.audio_bytes.saturating_sub(audio_packet_footprint(&removed));
                self.audio_packets = self.audio_packets.saturating_sub(1);
                self.evicted_audio_packets = self.evicted_audio_packets.saturating_add(1);
                return true;
            }
        }
        false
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

    /// Strictly enforce the memory cap so `retained_bytes() <= max_memory_bytes` holds
    /// whenever this returns (unless a single packet's footprint alone exceeds the cap).
    ///
    /// Eviction priority: (1) oldest complete GOPs while more than one GOP remains,
    /// (2) oldest audio packets (fine-grained) so a single active GOP is not destroyed by
    /// audio pressure, (3) the last remaining GOP when it alone still exceeds the cap.
    /// Step 3 closes the previous escape hatch where a single GOP could grow without bound
    /// (up to a full keyframe interval of bitrate, or indefinitely if IDRs stop arriving);
    /// the buffer then refills cleanly from the next IDR keyframe.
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
            if !self.evict_oldest_gop() {
                break;
            }
        }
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
    pub fn push_video(&self, mut packet: EncodedVideoPacket) -> PushOutcome {
        let mut state = self.state.write();

        if let Some(ref cfg) = packet.codec_config {
            if !cfg.is_empty() {
                state.latest_video_codec_config = Some(cfg.clone());
            }
        }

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

        let pkt_bytes = video_packet_footprint(&packet);
        let was_empty = state.gops.is_empty();
        if packet.is_keyframe {
            let start_pts = packet.pts_us;
            state.gops.push_back(GopBucket::new(packet));
            if was_empty {
                // Prune any pre-keyframe audio that precedes the first video IDR.
                state.prune_audio_before(start_pts);
            }
        } else if let Some(current_gop) = state.gops.back_mut() {
            current_gop.push(packet);
        }

        state.video_packets = state.video_packets.saturating_add(1);
        state.video_bytes = state.video_bytes.saturating_add(pkt_bytes);

        state.enforce_duration_window(self.retention_window_us());
        state.enforce_memory_cap(self.max_memory_bytes);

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

        let (last_pts_opt, last_dur) = {
            let track = state.audio_tracks.entry(track_id).or_default();
            if let Some(ref asc) = packet.audio_specific_config {
                if !asc.is_empty() {
                    track.latest_config = Some(asc.clone());
                }
            }
            (track.last_pts_us, track.last_duration_us)
        };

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

        let pkt_bytes = audio_packet_footprint(&packet);
        let pkt_pts = packet.pts_us;
        let pkt_dur = packet.duration_us;
        let track_mut = state.audio_tracks.entry(track_id).or_default();
        track_mut.last_pts_us = Some(pkt_pts);
        if pkt_dur > 0 {
            track_mut.last_duration_us = pkt_dur;
        }
        track_mut.packets.push_back(packet);

        state.audio_packets = state.audio_packets.saturating_add(1);
        state.audio_bytes = state.audio_bytes.saturating_add(pkt_bytes);

        if state.gops.is_empty() {
            state.enforce_duration_window(self.retention_window_us());
        }
        state.enforce_memory_cap(self.max_memory_bytes);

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
            buffered_duration_us: state.buffered_duration_us(),
            evicted_gops: state.evicted_gops,
            evicted_audio_packets: state.evicted_audio_packets,
            dropped_pre_keyframe: state.dropped_pre_keyframe,
            non_monotonic_video_packets: state.non_monotonic_video_packets,
            non_monotonic_audio_packets: state.non_monotonic_audio_packets,
            dropped_non_monotonic: state.dropped_non_monotonic,
            audio_tracks_present,
        }
    }

    /// Clear all retained GOPs, audio packets, and timestamp tracking state.
    ///
    /// Also releases the `VecDeque` heap capacity back to the allocator so a stopped
    /// pipeline does not keep the session's high-water-mark allocations alive at idle.
    /// Lifetime diagnostic counters (evictions/drops) are preserved across clears.
    pub fn clear(&self) {
        let mut state = self.state.write();
        state.gops.clear();
        state.gops.shrink_to_fit();
        for track in state.audio_tracks.values_mut() {
            track.packets.clear();
            track.packets.shrink_to_fit();
        }
        state.audio_tracks.clear();
        state.video_packets = 0;
        state.video_bytes = 0;
        state.audio_packets = 0;
        state.audio_bytes = 0;
        state.last_video_dts_us = None;
        state.last_video_duration_us = 0;
        state.latest_video_codec_config = None;
    }
}

fn packet_end_pts_us(pts_us: i64, duration_us: u64) -> i64 {
    let dur = i64::try_from(duration_us).unwrap_or(i64::MAX);
    pts_us.saturating_add(dur)
}
