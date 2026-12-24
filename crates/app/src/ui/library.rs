//! Asynchronous clip library scanner, 320px PNG thumbnail cache, filtering/sorting,
//! and responsive 16:9 card grid for `cliprs`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::UNIX_EPOCH;

use chrono::Local;
use cliprs_common::ClipMetadata;
use cliprs_editor::{extract_thumbnail, probe_clip, ClipProbe};
use crossbeam_channel::{unbounded, Receiver, Sender};
use directories::BaseDirs;
use egui::epaint::RectShape;
use egui::{
    Align, Align2, Color32, ColorImage, Context, CornerRadius, CursorIcon, Frame, Layout, Margin,
    Pos2, Rect, RichText, ScrollArea, Sense, Shadow, Shape, Stroke, StrokeKind, TextureHandle,
    TextureOptions, Ui, UiBuilder, Vec2,
};

use crate::ui::components::{self, Icon};
use crate::ui::theme::{
    font_medium, font_mono, font_regular, font_semibold, format_bytes, format_duration_short,
    text_secondary, ACCENT, BG_INPUT, BG_LETTERBOX, CORNER_CARD, CORNER_CONTROL, DESTRUCTIVE,
    DESTRUCTIVE_BORDER, DESTRUCTIVE_SOFT, OVERLAY_PILL_BG, SPACE_1, SPACE_2, SPACE_3, SPACE_4,
    SPACE_5, SPACE_6, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};

/// Maximum pixel width for cached library card thumbnails.
pub const THUMBNAIL_MAX_WIDTH: u32 = 320;

/// Byte budget for resident library thumbnail GPU textures (320px cards are ~225 KiB each).
///
/// Thumbnails are only decoded/uploaded for cards that actually become visible and the
/// least-recently-used textures are evicted once this budget is exceeded, so a library with
/// thousands of clips cannot pin hundreds of megabytes of textures at idle.
const THUMBNAIL_TEXTURE_BUDGET_BYTES: usize = 24 * 1024 * 1024;

const TOP_BAR_HEIGHT: f32 = 76.0;
const GRID_GAP: f32 = SPACE_4;
const GRID_MIN_CARD_WIDTH: f32 = 264.0;
const CARD_FOOTER_HEIGHT: f32 = 56.0;
const TARGET_THUMB_ASPECT: f32 = 16.0 / 9.0;

/// Sort order options for the clip library grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibrarySort {
    Newest,
    Oldest,
    Largest,
    Longest,
}

impl LibrarySort {
    pub const ALL: [Self; 4] = [Self::Newest, Self::Oldest, Self::Largest, Self::Longest];

    pub fn label(self) -> &'static str {
        match self {
            Self::Newest => "Newest",
            Self::Oldest => "Oldest",
            Self::Largest => "Largest",
            Self::Longest => "Longest",
        }
    }
}

/// Thumbnail loading lifecycle for a single clip card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailState {
    Pending,
    Ready,
    Failed,
}

/// Bounded, access-ordered cache of library thumbnail GPU textures.
struct ThumbnailTextureCache {
    entries: HashMap<String, CachedThumbnail>,
    budget_bytes: usize,
    frame: u64,
}

struct CachedThumbnail {
    texture: TextureHandle,
    bytes: usize,
    last_used_frame: u64,
}

impl ThumbnailTextureCache {
    fn new(budget_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            budget_bytes,
            frame: 0,
        }
    }

    /// Advance the access clock once per rendered library frame.
    fn begin_frame(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    /// Look up a texture and mark it as used in the current frame.
    fn get(&mut self, key: &str) -> Option<&TextureHandle> {
        let frame = self.frame;
        self.entries.get_mut(key).map(|entry| {
            entry.last_used_frame = frame;
            &entry.texture
        })
    }

    fn insert(&mut self, key: String, texture: TextureHandle) {
        let bytes = texture.byte_size();
        let last_used_frame = self.frame;
        let protected_key = key.clone();
        self.entries.insert(
            key,
            CachedThumbnail {
                texture,
                bytes,
                last_used_frame,
            },
        );
        self.evict_to_budget(Some(&protected_key));
    }

    fn remove(&mut self, key: &str) -> Option<TextureHandle> {
        self.entries.remove(key).map(|entry| entry.texture)
    }

    fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.entries.retain(|key, _| keep(key));
    }

    fn total_bytes(&self) -> usize {
        self.entries.values().map(|entry| entry.bytes).sum()
    }

    /// Evict least-recently-used textures until the byte budget is met.
    ///
    /// The texture that was just inserted is protected so it always remains available for its
    /// first paint; every other texture is eligible, which keeps the cache bounded even when
    /// thumbnail results arrive while the library view is not rendering (so the access clock is
    /// not advancing).
    fn evict_to_budget(&mut self, protected_key: Option<&str>) {
        let mut total = self.total_bytes();
        if total <= self.budget_bytes {
            return;
        }

        let mut candidates: Vec<(String, u64)> = self
            .entries
            .iter()
            .filter(|(key, _)| Some(key.as_str()) != protected_key)
            .map(|(key, entry)| (key.clone(), entry.last_used_frame))
            .collect();
        candidates.sort_by_key(|(_, last_used)| *last_used);

        for (key, _) in candidates {
            if total <= self.budget_bytes {
                break;
            }
            if let Some(removed) = self.entries.remove(&key) {
                total = total.saturating_sub(removed.bytes);
            }
        }
    }
}

/// Indexed clip entry combining filesystem metadata and pure-Rust MP4 probe info.
#[derive(Debug, Clone)]
pub struct LibraryClip {
    pub metadata: ClipMetadata,
    pub probe: ClipProbe,
    pub cache_key: String,
    pub thumbnail_path: PathBuf,
    pub thumbnail_state: ThumbnailState,
}

/// Active background job progress overlays shown on matching cards in the clip library grid.
#[derive(Debug, Clone, Copy, Default)]
pub struct ActiveClipJobs<'a> {
    pub compressing: Option<(&'a Path, f32)>,
    pub uploading: Option<(&'a Path, f32)>,
}

/// User actions emitted from the clip library view to the root application shell.
#[derive(Debug, Clone)]
pub enum LibraryAction {
    OpenInEditor(Box<LibraryClip>),
    CopyToClipboard(PathBuf),
    UploadToNestrip(Box<LibraryClip>),
    OpenFolder(PathBuf),
    QuickCompressDiscord(Box<LibraryClip>),
    RenameClip { old_path: PathBuf, new_stem: String },
    DeleteClip(PathBuf),
    OpenClipsFolder,
    Refresh,
}

enum ScanMessage {
    Started {
        generation: u64,
    },
    ClipFound {
        generation: u64,
        clip: Box<LibraryClip>,
    },
    Finished {
        generation: u64,
        error: Option<String>,
    },
}

struct ThumbJob {
    cache_key: String,
    clip_path: PathBuf,
    thumb_path: PathBuf,
    seek_secs: f64,
    ctx: Context,
}

struct ThumbResult {
    cache_key: String,
    thumb_path: PathBuf,
    image: Option<ColorImage>,
}

enum CardOutcome {
    Action(LibraryAction),
    RequestRename(PathBuf, String),
    RequestDelete(PathBuf, String),
}

/// Asynchronous clip library manager and UI state.
pub struct ClipLibrary {
    clips: Vec<LibraryClip>,
    textures: ThumbnailTextureCache,
    requested_thumbs: HashSet<String>,
    search_query: String,
    focus_search_next_frame: bool,
    selected_tag: Option<String>,
    sort: LibrarySort,
    pending_delete: Option<(PathBuf, String)>,
    pending_rename: Option<(PathBuf, String)>,
    is_scanning: bool,
    last_scan_error: Option<String>,
    scan_generation: Arc<AtomicU64>,
    active_generation: u64,
    stream_during_scan: bool,
    pending_scan_clips: Vec<LibraryClip>,
    scan_tx: Sender<ScanMessage>,
    scan_rx: Receiver<ScanMessage>,
    thumb_job_tx: Option<Sender<ThumbJob>>,
    thumb_res_rx: Receiver<ThumbResult>,
    thumb_worker: Option<JoinHandle<()>>,
    thumb_cache_dir: PathBuf,
}

impl ClipLibrary {
    /// Create a new clip library with its persistent background thumbnail worker.
    pub fn new() -> Self {
        let (scan_tx, scan_rx) = unbounded();
        let (thumb_job_tx, thumb_job_rx) = unbounded::<ThumbJob>();
        let (thumb_res_tx, thumb_res_rx) = unbounded::<ThumbResult>();

        let thumb_cache_dir = default_thumbnail_cache_dir();

        let thumb_worker = thread::Builder::new()
            .name("cliprs-thumbs".to_string())
            .spawn(move || run_thumbnail_worker(thumb_job_rx, thumb_res_tx))
            .ok();

        Self {
            clips: Vec::new(),
            textures: ThumbnailTextureCache::new(THUMBNAIL_TEXTURE_BUDGET_BYTES),
            requested_thumbs: HashSet::new(),
            search_query: String::new(),
            focus_search_next_frame: false,
            selected_tag: None,
            sort: LibrarySort::Newest,
            pending_delete: None,
            pending_rename: None,
            is_scanning: false,
            last_scan_error: None,
            scan_generation: Arc::new(AtomicU64::new(0)),
            active_generation: 0,
            stream_during_scan: true,
            pending_scan_clips: Vec::new(),
            scan_tx,
            scan_rx,
            thumb_job_tx: Some(thumb_job_tx),
            thumb_res_rx,
            thumb_worker,
            thumb_cache_dir,
        }
    }

    /// Borrow all currently indexed clips.
    pub fn clips(&self) -> &[LibraryClip] {
        &self.clips
    }

    /// Total number of clips currently indexed in the library.
    pub fn clip_count(&self) -> usize {
        self.clips.len()
    }

    /// Total disk usage in bytes across all currently indexed clips.
    pub fn total_size_bytes(&self) -> u64 {
        self.clips.iter().map(|c| c.metadata.size_bytes).sum()
    }

    /// Focus the library search input on the next frame (triggered by `Cmd/Ctrl+K` or `/`).
    pub fn focus_search(&mut self) {
        self.focus_search_next_frame = true;
    }

    /// Returns `true` when a library modal dialog (delete or rename) is currently open.
    pub fn has_modal_open(&self) -> bool {
        self.pending_delete.is_some() || self.pending_rename.is_some()
    }

    /// Update an indexed clip in place after a safe on-disk rename, preserving its already-loaded
    /// GPU thumbnail texture so the card updates instantaneously without blinking.
    pub fn apply_renamed_clip(&mut self, old_path: &Path, new_path: &Path) -> Option<LibraryClip> {
        let new_filename = new_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())?;
        let new_tag = infer_game_tag_from_filename(new_path);
        let mtime_secs = fs::metadata(new_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut updated: Option<LibraryClip> = None;
        let mut key_moves: Vec<(String, String)> = Vec::new();

        for clip in self
            .clips
            .iter_mut()
            .chain(self.pending_scan_clips.iter_mut())
        {
            if clip.metadata.path == old_path {
                let old_key = clip.cache_key.clone();
                let new_key = thumbnail_cache_key(new_path, clip.probe.size_bytes, mtime_secs);
                let new_thumb_path = self.thumb_cache_dir.join(format!("{new_key}.png"));
                if clip.thumbnail_path.is_file() && !new_thumb_path.exists() {
                    let _ = fs::rename(&clip.thumbnail_path, &new_thumb_path);
                }

                clip.metadata.id = new_filename.clone();
                clip.metadata.path = new_path.to_path_buf();
                clip.metadata.filename = new_filename.clone();
                clip.metadata.game_tag = new_tag.clone();
                clip.cache_key = new_key.clone();
                clip.thumbnail_path = new_thumb_path.clone();
                if new_thumb_path.is_file() {
                    clip.metadata.thumbnail_path = Some(new_thumb_path);
                }

                key_moves.push((old_key, new_key));
                if updated.is_none() {
                    updated = Some(clip.clone());
                }
            }
        }

        for (old_key, new_key) in key_moves {
            if old_key != new_key {
                if let Some(tex) = self.textures.remove(&old_key) {
                    self.textures.insert(new_key.clone(), tex);
                }
                if self.requested_thumbs.remove(&old_key) {
                    self.requested_thumbs.insert(new_key);
                }
            }
        }

        if self
            .pending_rename
            .as_ref()
            .is_some_and(|(p, _)| p == old_path)
        {
            self.pending_rename = None;
        }
        if self
            .pending_delete
            .as_ref()
            .is_some_and(|(p, _)| p == old_path)
        {
            self.pending_delete = None;
        }

        self.prune_selected_tag();
        updated
    }

    /// Lookup a clip by exact filesystem path.
    pub fn find_by_path(&self, path: &Path) -> Option<&LibraryClip> {
        self.clips.iter().find(|c| c.metadata.path == path)
    }

    /// Return the newest clip in the library (if any).
    pub fn latest_clip(&self) -> Option<&LibraryClip> {
        self.clips.iter().max_by_key(|c| c.metadata.created_at_utc)
    }

    /// Remove a clip matching `path` from the library, drop its cached thumbnail texture if unused,
    /// and clear any matching pending delete confirmation state.
    pub fn remove_clip_by_path(&mut self, path: &Path) {
        let mut removed_keys: Vec<String> = Vec::new();
        self.clips.retain(|clip| {
            if clip.metadata.path == path {
                removed_keys.push(clip.cache_key.clone());
                false
            } else {
                true
            }
        });
        self.pending_scan_clips.retain(|clip| {
            if clip.metadata.path == path {
                removed_keys.push(clip.cache_key.clone());
                false
            } else {
                true
            }
        });

        for key in removed_keys {
            let still_referenced = self.clips.iter().any(|c| c.cache_key == key)
                || self.pending_scan_clips.iter().any(|c| c.cache_key == key);
            if !still_referenced {
                self.textures.remove(&key);
                self.requested_thumbs.remove(&key);
            }
        }

        if self
            .pending_delete
            .as_ref()
            .is_some_and(|(pending_path, _)| pending_path == path)
        {
            self.pending_delete = None;
        }
        if self
            .pending_rename
            .as_ref()
            .is_some_and(|(pending_path, _)| pending_path == path)
        {
            self.pending_rename = None;
        }

        self.prune_selected_tag();
    }

    /// Trigger a non-blocking background directory scan of `output_dir`.
    pub fn request_scan(&mut self, output_dir: PathBuf, ctx: Context) {
        let next_gen = self.scan_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.active_generation = next_gen;
        self.is_scanning = true;
        self.last_scan_error = None;
        self.pending_scan_clips.clear();

        let latest_gen = Arc::clone(&self.scan_generation);
        let scan_tx = self.scan_tx.clone();
        let thumb_cache_dir = self.thumb_cache_dir.clone();

        let _ = thread::Builder::new()
            .name("cliprs-scanner".to_string())
            .spawn(move || {
                let _ = scan_tx.send(ScanMessage::Started {
                    generation: next_gen,
                });

                if !output_dir.exists() {
                    let _ = scan_tx.send(ScanMessage::Finished {
                        generation: next_gen,
                        error: None,
                    });
                    ctx.request_repaint();
                    return;
                }

                let entries = match fs::read_dir(&output_dir) {
                    Ok(rd) => rd,
                    Err(err) => {
                        let _ = scan_tx.send(ScanMessage::Finished {
                            generation: next_gen,
                            error: Some(format!(
                                "Failed to read clips folder '{}': {err}",
                                output_dir.display()
                            )),
                        });
                        ctx.request_repaint();
                        return;
                    }
                };

                let mut mp4_paths: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok().map(|entry| entry.path()))
                    .filter(|p| is_indexable_mp4(p))
                    .collect();

                // Probe newest files first so fresh clips appear immediately in the grid.
                mp4_paths.sort_by(|a, b| {
                    let ma = fs::metadata(a).and_then(|m| m.modified()).ok();
                    let mb = fs::metadata(b).and_then(|m| m.modified()).ok();
                    mb.cmp(&ma).then_with(|| b.cmp(a))
                });

                for path in mp4_paths {
                    if latest_gen.load(Ordering::Acquire) != next_gen {
                        return;
                    }
                    match probe_clip(&path) {
                        Ok(probe) => {
                            let tag = infer_game_tag_from_filename(&path);
                            let mut metadata = probe.to_clip_metadata(&path, tag);
                            let mtime_secs = fs::metadata(&path)
                                .ok()
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            let cache_key =
                                thumbnail_cache_key(&path, probe.size_bytes, mtime_secs);
                            let thumb_path = thumb_cache_dir.join(format!("{cache_key}.png"));
                            if thumb_path.is_file() {
                                metadata.thumbnail_path = Some(thumb_path.clone());
                            }
                            let clip = LibraryClip {
                                metadata,
                                probe,
                                cache_key,
                                thumbnail_path: thumb_path,
                                thumbnail_state: ThumbnailState::Pending,
                            };
                            if scan_tx
                                .send(ScanMessage::ClipFound {
                                    generation: next_gen,
                                    clip: Box::new(clip),
                                })
                                .is_err()
                            {
                                return;
                            }
                            ctx.request_repaint();
                        }
                        Err(err) => {
                            tracing::debug!(
                                path = %path.display(),
                                error = %err,
                                "skipping non-playable or partial MP4 during library scan"
                            );
                        }
                    }
                }

                let _ = scan_tx.send(ScanMessage::Finished {
                    generation: next_gen,
                    error: None,
                });
                ctx.request_repaint();
            });
    }

    /// Poll background scan and thumbnail worker queues without blocking.
    pub fn poll_background(&mut self, ctx: &Context) {
        while let Ok(msg) = self.scan_rx.try_recv() {
            match msg {
                ScanMessage::Started { generation } => {
                    if generation == self.active_generation {
                        self.stream_during_scan = self.clips.is_empty();
                        self.pending_scan_clips.clear();
                    }
                }
                ScanMessage::ClipFound {
                    generation,
                    mut clip,
                } => {
                    if generation != self.active_generation {
                        continue;
                    }
                    if self.textures.contains_key(&clip.cache_key) {
                        clip.thumbnail_state = ThumbnailState::Ready;
                    }
                    // Thumbnails are decoded lazily by `show` for cards in the viewport; the
                    // scanner never eagerly extracts/uploads a texture for the whole library.
                    if self.stream_during_scan {
                        self.pending_scan_clips.push(*clip.clone());
                        self.clips.push(*clip);
                    } else {
                        self.pending_scan_clips.push(*clip);
                    }
                }
                ScanMessage::Finished { generation, error } => {
                    if generation != self.active_generation {
                        continue;
                    }
                    self.is_scanning = false;
                    self.last_scan_error = error;
                    self.clips = std::mem::take(&mut self.pending_scan_clips);

                    // Drop orphaned textures for deleted/replaced clips to keep RAM lean.
                    let valid_keys: HashSet<&str> =
                        self.clips.iter().map(|c| c.cache_key.as_str()).collect();
                    self.textures.retain(|k| valid_keys.contains(k));
                    self.requested_thumbs
                        .retain(|k| valid_keys.contains(k.as_str()));

                    if self
                        .pending_delete
                        .as_ref()
                        .is_some_and(|(pending_path, _)| {
                            !self.clips.iter().any(|c| c.metadata.path == *pending_path)
                        })
                    {
                        self.pending_delete = None;
                    }

                    self.prune_selected_tag();
                }
            }
        }

        while let Ok(res) = self.thumb_res_rx.try_recv() {
            // Always clear in-flight tracking on completion so failed thumbnails retry on Refresh
            // (ready thumbnails remain guarded by `self.textures.contains_key`).
            self.requested_thumbs.remove(&res.cache_key);
            match res.image {
                Some(color_img) => {
                    let handle = ctx.load_texture(
                        format!("clip-thumb-{}", res.cache_key),
                        color_img,
                        TextureOptions::LINEAR,
                    );
                    self.textures.insert(res.cache_key.clone(), handle);
                    for clip in self
                        .clips
                        .iter_mut()
                        .chain(self.pending_scan_clips.iter_mut())
                    {
                        if clip.cache_key == res.cache_key {
                            clip.thumbnail_state = ThumbnailState::Ready;
                            clip.metadata.thumbnail_path = Some(res.thumb_path.clone());
                        }
                    }
                }
                None => {
                    for clip in self
                        .clips
                        .iter_mut()
                        .chain(self.pending_scan_clips.iter_mut())
                    {
                        if clip.cache_key == res.cache_key {
                            clip.thumbnail_state = ThumbnailState::Failed;
                        }
                    }
                }
            }
        }
    }

    fn prune_selected_tag(&mut self) {
        if let Some(ref tag) = self.selected_tag {
            let exists = self.clips.iter().any(|c| {
                c.metadata
                    .game_tag
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(tag))
            });
            if !exists {
                self.selected_tag = None;
            }
        }
    }

    fn enqueue_thumbnail(&mut self, clip_idx: usize, ctx: &Context) {
        let Some(clip) = self.clips.get(clip_idx) else {
            return;
        };
        let cache_key = clip.cache_key.clone();
        if self.requested_thumbs.contains(&cache_key) || self.textures.contains_key(&cache_key) {
            return;
        }
        let Some(ref tx) = self.thumb_job_tx else {
            return;
        };
        let seek_secs = if clip.probe.duration_secs > 1.5 {
            (clip.probe.duration_secs * 0.2).min(1.0)
        } else {
            0.0
        };
        let clip_path = clip.metadata.path.clone();
        let thumb_path = clip.thumbnail_path.clone();
        self.requested_thumbs.insert(cache_key.clone());
        let _ = tx.send(ThumbJob {
            cache_key,
            clip_path,
            thumb_path,
            seek_secs,
            ctx: ctx.clone(),
        });
    }

    /// Render the clip library top bar, game filter, responsive 16:9 card grid,
    /// empty states, and delete/rename modals.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        save_hotkey: &str,
        output_dir: &Path,
        active_jobs: ActiveClipJobs<'_>,
    ) -> Option<LibraryAction> {
        let mut action: Option<LibraryAction> = None;
        let modal_open = self.has_modal_open();

        ui.spacing_mut().item_spacing = Vec2::ZERO;

        if let Some(bar_action) = self.render_top_bar(ui) {
            action = Some(bar_action);
        }

        // Optional scan error banner
        if let Some(ref err) = self.last_scan_error {
            Frame::NONE
                .inner_margin(Margin {
                    left: SPACE_6 as i8,
                    right: SPACE_6 as i8,
                    top: SPACE_3 as i8,
                    bottom: 0,
                })
                .show(ui, |ui| {
                    Frame::NONE
                        .fill(DESTRUCTIVE_SOFT)
                        .stroke(Stroke::new(1.0, DESTRUCTIVE_BORDER))
                        .corner_radius(CORNER_CONTROL)
                        .inner_margin(Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8))
                        .shadow(Shadow::NONE)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = SPACE_2;
                                components::icon_widget(ui, Icon::AlertCircle, 15.0, DESTRUCTIVE);
                                ui.label(
                                    RichText::new(err)
                                        .font(font_regular(12.5))
                                        .color(TEXT_PRIMARY),
                                );
                            });
                        });
                });
        }

        if self.clips.is_empty() && !self.is_scanning {
            if let Some(empty_action) = render_empty_library_state(ui, save_hotkey, output_dir) {
                action = Some(empty_action);
            }
        } else if self.clips.is_empty() && self.is_scanning {
            render_scanning_library_state(ui);
        } else {
            let visible_indices = filter_and_sort_clips(
                &self.clips,
                &self.search_query,
                self.selected_tag.as_deref(),
                self.sort,
            );

            if visible_indices.is_empty() {
                if render_filtered_empty_state(ui) {
                    self.search_query.clear();
                    self.selected_tag = None;
                }
            } else {
                let grid_top_margin = SPACE_1;
                let mut delete_request: Option<(PathBuf, String)> = None;
                let mut rename_request: Option<(PathBuf, String)> = None;

                // Split borrows: cards read clip metadata while the texture cache is mutated to
                // record LRU access. Missing thumbnails for visible cards are collected and
                // enqueued after the scroll area closure.
                let clips = &self.clips;
                let textures = &mut self.textures;
                textures.begin_frame();
                let mut visible_missing: Vec<usize> = Vec::new();

                ScrollArea::vertical()
                    .id_salt("clip_library_grid_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        Frame::NONE
                            .inner_margin(Margin {
                                left: SPACE_6 as i8,
                                right: SPACE_6 as i8,
                                top: grid_top_margin as i8,
                                bottom: SPACE_6 as i8,
                            })
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing = Vec2::ZERO;
                                let avail_width = (ui.available_width() - 1.0).max(1.0);
                                let (cols, card_width) = compute_grid_layout(avail_width);

                                for (row_idx, row_indices) in
                                    visible_indices.chunks(cols).enumerate()
                                {
                                    if row_idx > 0 {
                                        ui.add_space(GRID_GAP);
                                    }
                                    ui.horizontal_top(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(GRID_GAP, 0.0);
                                        for &clip_idx in row_indices {
                                            let clip = &clips[clip_idx];
                                            let compress_progress = active_jobs
                                                .compressing
                                                .filter(|(p, _)| *p == clip.metadata.path.as_path())
                                                .map(|(_, prog)| prog);
                                            let upload_progress = active_jobs
                                                .uploading
                                                .filter(|(p, _)| *p == clip.metadata.path.as_path())
                                                .map(|(_, prog)| prog);

                                            ui.allocate_ui_with_layout(
                                                Vec2::new(card_width, 0.0),
                                                Layout::top_down(Align::Min),
                                                |ui| {
                                                    ui.set_width(card_width);
                                                    ui.set_max_width(card_width);
                                                    let card_size = Vec2::new(
                                                        card_width,
                                                        (card_width / TARGET_THUMB_ASPECT).round()
                                                            + CARD_FOOTER_HEIGHT,
                                                    );
                                                    let card_rect = Rect::from_min_size(
                                                        ui.cursor().min,
                                                        card_size,
                                                    );
                                                    if !ui.is_rect_visible(card_rect) {
                                                        // Preserve grid layout without touching the
                                                        // thumbnail cache for offscreen rows.
                                                        ui.allocate_exact_size(
                                                            card_size,
                                                            Sense::hover(),
                                                        );
                                                        return;
                                                    }
                                                    let texture = textures.get(&clip.cache_key);
                                                    if texture.is_none() {
                                                        visible_missing.push(clip_idx);
                                                    }
                                                    if let Some(outcome) = render_clip_card(
                                                        ui,
                                                        clip,
                                                        texture,
                                                        card_width,
                                                        compress_progress,
                                                        upload_progress,
                                                        modal_open,
                                                    ) {
                                                        match outcome {
                                                            CardOutcome::Action(a) => {
                                                                action = Some(a);
                                                            }
                                                            CardOutcome::RequestRename(
                                                                path,
                                                                stem,
                                                            ) => {
                                                                rename_request = Some((path, stem));
                                                            }
                                                            CardOutcome::RequestDelete(
                                                                path,
                                                                title,
                                                            ) => {
                                                                delete_request =
                                                                    Some((path, title));
                                                            }
                                                        }
                                                    }
                                                },
                                            );
                                        }
                                    });
                                }
                            });
                    });

                for clip_idx in visible_missing {
                    if !self.textures.contains_key(&self.clips[clip_idx].cache_key) {
                        self.enqueue_thumbnail(clip_idx, ui.ctx());
                    }
                }

                if let Some(req) = delete_request {
                    self.pending_delete = Some(req);
                }
                if let Some(req) = rename_request {
                    self.pending_rename = Some(req);
                }
            }
        }

        // 4. Delete Confirmation Modal
        if let Some((path, filename)) = self.pending_delete.clone() {
            match components::confirm_delete_modal(ui.ctx(), &filename) {
                Some(true) => {
                    self.pending_delete = None;
                    action = Some(LibraryAction::DeleteClip(path));
                }
                Some(false) => {
                    self.pending_delete = None;
                }
                None => {}
            }
        }

        // 5. Rename Clip Modal
        if let Some((old_path, mut stem)) = self.pending_rename.take() {
            let validation_err = crate::ui::sanitize_clip_rename_stem(&stem).err();
            match components::rename_clip_modal(ui.ctx(), &mut stem, validation_err.as_deref()) {
                Some(true) => {
                    action = Some(LibraryAction::RenameClip {
                        old_path,
                        new_stem: stem,
                    });
                }
                Some(false) => {}
                None => {
                    self.pending_rename = Some((old_path, stem));
                }
            }
        }

        action
    }

    fn render_top_bar(&mut self, ui: &mut Ui) -> Option<LibraryAction> {
        let mut action = None;
        Frame::NONE
            .inner_margin(Margin::symmetric(24, 0))
            .show(ui, |ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), TOP_BAR_HEIGHT),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        if !self.clips.is_empty() {
                            ui.label(RichText::new("Clips").font(font_semibold(22.0)));
                            ui.add_space(SPACE_1);
                            ui.label(text_secondary(format_library_stats(
                                self.clips.len(),
                                self.total_size_bytes(),
                            )));
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if !self.clips.is_empty()
                                && components::icon_button(
                                    ui,
                                    Icon::Folder,
                                    "Open clips folder",
                                    false,
                                    false,
                                )
                                .clicked()
                            {
                                action = Some(LibraryAction::OpenClipsFolder);
                            }
                            if ui
                                .add_enabled_ui(!self.is_scanning, |ui| {
                                    components::icon_button(
                                        ui,
                                        Icon::Refresh,
                                        "Refresh library",
                                        false,
                                        false,
                                    )
                                })
                                .inner
                                .clicked()
                            {
                                action = Some(LibraryAction::Refresh);
                            }
                            if self.clips.is_empty() {
                                self.focus_search_next_frame = false;
                                return;
                            }
                            let sorts =
                                LibrarySort::ALL.map(|sort| (sort, sort.label().to_owned()));
                            let label = self.sort.label();
                            components::dropdown_select(
                                ui,
                                "library_sort_dropdown",
                                &mut self.sort,
                                label,
                                &sorts,
                                112.0,
                            );
                            let tags = available_game_tags(&self.clips);
                            if !tags.is_empty() {
                                let mut games = vec![(None, "All games".to_owned())];
                                games.extend(tags.into_iter().map(|tag| (Some(tag.clone()), tag)));
                                let label = self
                                    .selected_tag
                                    .as_deref()
                                    .unwrap_or("All games")
                                    .to_owned();
                                components::dropdown_select(
                                    ui,
                                    "library_games",
                                    &mut self.selected_tag,
                                    &label,
                                    &games,
                                    158.0,
                                );
                            }
                            let width = ui.available_width().clamp(140.0, 280.0);
                            let search = components::search_input(
                                ui,
                                &mut self.search_query,
                                "Search clips or games",
                                width,
                            );
                            if self.focus_search_next_frame {
                                search.request_focus();
                                self.focus_search_next_frame = false;
                            }
                        });
                    },
                );
            });
        action
    }
}

impl Default for ClipLibrary {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ClipLibrary {
    fn drop(&mut self) {
        self.thumb_job_tx.take();
        if let Some(handle) = self.thumb_worker.take() {
            let _ = handle.join();
        }
    }
}

/// Compute `(columns, card_width)` for a responsive 16:9 grid without horizontal overflow.
pub fn compute_grid_layout(available_width: f32) -> (usize, f32) {
    let avail = available_width.max(GRID_MIN_CARD_WIDTH);
    let cols = ((avail + GRID_GAP) / (GRID_MIN_CARD_WIDTH + GRID_GAP))
        .floor()
        .clamp(1.0, 6.0) as usize;
    let total_gaps = GRID_GAP * cols.saturating_sub(1) as f32;
    let card_width = ((avail - total_gaps) / cols as f32).floor().max(1.0);
    (cols, card_width)
}

fn render_empty_library_state(
    ui: &mut Ui,
    save_hotkey: &str,
    output_dir: &Path,
) -> Option<LibraryAction> {
    ui.add_space(((ui.available_height() - 212.0) * 0.42).max(12.0));
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        components::icon_widget(ui, Icon::Film, 32.0, TEXT_MUTED);
        ui.add_space(SPACE_4);
        ui.label(RichText::new("Save your first clip").font(font_semibold(22.0)));
        ui.add_space(SPACE_2);
        let hint = if save_hotkey.is_empty() {
            "Use Save clip to keep your latest replay.".to_owned()
        } else {
            format!("Press {save_hotkey} to save your latest replay.")
        };
        ui.label(
            RichText::new(hint)
                .font(font_regular(14.0))
                .color(TEXT_SECONDARY),
        );
        ui.add_space(SPACE_5);
        components::secondary_button(ui, Some(Icon::Folder), "Open clips folder")
            .on_hover_text(output_dir.display().to_string())
            .clicked()
            .then_some(LibraryAction::OpenClipsFolder)
    })
    .inner
}

/// Format compact library count & total disk usage (e.g. `"3 clips · 4.6 MB"`).
pub fn format_library_stats(clip_count: usize, total_bytes: u64) -> String {
    let word = if clip_count == 1 { "clip" } else { "clips" };
    format!("{clip_count} {word} · {}", format_bytes(total_bytes))
}

fn render_scanning_library_state(ui: &mut Ui) {
    ui.add_space((ui.available_height() - 60.0).max(0.0) * 0.42);
    ui.vertical_centered(|ui| {
        ui.spinner();
        ui.add_space(SPACE_3);
        ui.label(text_secondary("Scanning clips…"));
    });
}

fn render_filtered_empty_state(ui: &mut Ui) -> bool {
    ui.add_space((ui.available_height() - 136.0).max(0.0) * 0.42);
    ui.vertical_centered(|ui| {
        components::icon_widget(ui, Icon::Search, 32.0, TEXT_SECONDARY);
        ui.add_space(SPACE_4);
        ui.label(RichText::new("No matching clips").font(font_semibold(20.0)));
        ui.add_space(SPACE_4);
        components::secondary_button(ui, None, "Clear filters").clicked()
    })
    .inner
}

fn render_clip_card(
    ui: &mut Ui,
    clip: &LibraryClip,
    texture: Option<&TextureHandle>,
    card_width: f32,
    compress_progress: Option<f32>,
    upload_progress: Option<f32>,
    modal_open: bool,
) -> Option<CardOutcome> {
    let thumb_height = (card_width / TARGET_THUMB_ASPECT).round();
    let card_size = Vec2::new(card_width, thumb_height + CARD_FOOTER_HEIGHT);
    let (card_rect, _) = ui.allocate_exact_size(card_size, Sense::hover());

    if !ui.is_rect_visible(card_rect) {
        return None;
    }

    let card_id = ui.make_persistent_id(("clip_card", &clip.cache_key));
    let card_resp = ui.interact(card_rect, card_id, Sense::click());
    let card_hovered = !modal_open && ui.rect_contains_pointer(card_rect);
    let hover_t = ui
        .ctx()
        .animate_bool_responsive(card_id.with("hover"), card_hovered);

    if card_hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let thumb_rect = Rect::from_min_size(card_rect.min, Vec2::new(card_width, thumb_height));
    let top_radius = CORNER_CARD;
    {
        let thumb_painter = ui.painter_at(thumb_rect);
        if let Some(tex) = texture {
            let uv = compute_cover_uv(tex.resolution(), TARGET_THUMB_ASPECT);
            thumb_painter.add(Shape::Rect(
                RectShape::filled(thumb_rect, top_radius, Color32::WHITE)
                    .with_texture(tex.id(), uv),
            ));
        } else {
            thumb_painter.rect_filled(thumb_rect, top_radius, BG_INPUT);
            let icon_col = match clip.thumbnail_state {
                ThumbnailState::Failed => TEXT_MUTED.gamma_multiply(0.40),
                ThumbnailState::Pending | ThumbnailState::Ready => TEXT_MUTED.gamma_multiply(0.58),
            };
            components::paint_icon(
                &thumb_painter,
                Rect::from_center_size(thumb_rect.center(), Vec2::splat(24.0)),
                Icon::Film,
                icon_col,
                1.55,
            );
        }

        // Crisp 1px inset pure-white 10% image outline
        components::paint_image_outline(&thumb_painter, thumb_rect, top_radius);

        let job_overlay = upload_progress
            .map(|p| ("Uploading", p))
            .or_else(|| compress_progress.map(|p| ("Compressing", p)));

        let bottom_pill_y =
            thumb_rect.bottom() - SPACE_2 - if job_overlay.is_some() { 3.0 } else { 0.0 };

        // Bottom-right tabular mono duration pill
        let dur_text = format_duration_short(clip.probe.duration_secs);
        components::overlay_pill(
            &thumb_painter,
            Pos2::new(thumb_rect.right() - SPACE_2, bottom_pill_y),
            Align2::RIGHT_BOTTOM,
            &dur_text,
            font_mono(11.0),
            TEXT_PRIMARY,
            OVERLAY_PILL_BG,
        );

        // Bottom-left upload / compression progress bar + pill, or multi-track audio badge (> 1 track)
        if let Some((verb, progress)) = job_overlay {
            let clamped = progress.clamp(0.0, 1.0);
            let bar_rect = Rect::from_min_max(
                Pos2::new(thumb_rect.left(), thumb_rect.bottom() - 3.0),
                thumb_rect.max,
            );
            thumb_painter.rect_filled(bar_rect, CornerRadius::ZERO, BG_LETTERBOX);
            if clamped > 0.001 {
                let fill_rect = Rect::from_min_max(
                    bar_rect.min,
                    Pos2::new(
                        bar_rect.left() + bar_rect.width() * clamped,
                        bar_rect.bottom(),
                    ),
                );
                thumb_painter.rect_filled(fill_rect, CornerRadius::ZERO, ACCENT);
            }
            let pct = (clamped * 100.0).round() as u32;
            let status_label = format!("{verb} {pct}%");
            components::overlay_pill(
                &thumb_painter,
                Pos2::new(thumb_rect.left() + SPACE_2, bottom_pill_y),
                Align2::LEFT_BOTTOM,
                &status_label,
                font_mono(10.5),
                TEXT_PRIMARY,
                OVERLAY_PILL_BG,
            );
        } else if clip.probe.audio_tracks.len() > 1 {
            let trk_label = format!("{} trk", clip.probe.audio_tracks.len());
            components::overlay_pill(
                &thumb_painter,
                Pos2::new(thumb_rect.left() + SPACE_2, bottom_pill_y),
                Align2::LEFT_BOTTOM,
                &trk_label,
                font_mono(10.5),
                TEXT_SECONDARY,
                OVERLAY_PILL_BG,
            );
        }
    }

    if hover_t > 0.01 {
        ui.painter().rect_stroke(
            thumb_rect,
            CORNER_CARD,
            Stroke::new(1.5, ACCENT.gamma_multiply(hover_t)),
            StrokeKind::Inside,
        );
    }

    let display_title = format_clip_title(clip);
    let mut title_clicked = false;
    let footer_inner = Rect::from_min_max(
        Pos2::new(card_rect.left(), thumb_rect.bottom() + 10.0),
        Pos2::new(card_rect.right() - 34.0, card_rect.bottom() - 10.0),
    );

    ui.scope_builder(
        UiBuilder::new()
            .max_rect(footer_inner)
            .layout(Layout::top_down(Align::Min)),
        |ui| {
            ui.set_width(footer_inner.width());
            ui.set_max_width(footer_inner.width());
            ui.spacing_mut().item_spacing = Vec2::new(0.0, SPACE_1);

            // Row 1: Readable formatted clip title (full filename on hover tooltip)
            let title_resp = ui.add(
                egui::Label::new(
                    RichText::new(&display_title)
                        .font(font_medium(14.0))
                        .color(TEXT_PRIMARY),
                )
                .truncate()
                .selectable(false)
                .sense(Sense::click()),
            );
            if title_resp.on_hover_text(&clip.metadata.filename).clicked() {
                title_clicked = true;
            }

            let local_time = clip
                .metadata
                .created_at_utc
                .with_timezone(&Local)
                .format("%b %d, %H:%M")
                .to_string();
            let size = format_bytes(clip.metadata.size_bytes);
            let meta = if display_title.starts_with(&local_time) {
                size
            } else {
                format!("{local_time}  ·  {size}")
            };
            ui.add(
                egui::Label::new(text_secondary(meta))
                    .truncate()
                    .selectable(false),
            )
            .on_hover_text(format!(
                "{}p · {:.0} fps · {} audio tracks",
                clip.probe.height,
                clip.probe.fps,
                clip.probe.audio_tracks.len()
            ));
        },
    );

    let menu_rect = Align2::RIGHT_TOP.anchor_size(
        Pos2::new(card_rect.right(), thumb_rect.bottom() + 4.0),
        Vec2::splat(30.0),
    );
    let more = ui
        .interact(menu_rect, card_id.with("actions"), Sense::click())
        .on_hover_text("Clip actions")
        .on_hover_cursor(CursorIcon::PointingHand);
    let color = if more.hovered() || more.has_focus() {
        TEXT_PRIMARY
    } else {
        TEXT_MUTED
    };
    for offset in [-5.0, 0.0, 5.0] {
        ui.painter()
            .circle_filled(menu_rect.center() + Vec2::new(offset, 0.0), 1.5, color);
    }
    let mut outcome = None;
    egui::Popup::menu(&more).width(188.0).show(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        if ui.button("Copy clip").clicked() {
            outcome = Some(CardOutcome::Action(LibraryAction::CopyToClipboard(
                clip.metadata.path.clone(),
            )));
        }
        if ui.button("Rename…").clicked() {
            let stem = clip
                .metadata
                .path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            outcome = Some(CardOutcome::RequestRename(clip.metadata.path.clone(), stem));
        }
        if ui.button("Show in folder").clicked() {
            outcome = Some(CardOutcome::Action(LibraryAction::OpenFolder(
                clip.metadata.path.clone(),
            )));
        }
        ui.separator();
        if ui
            .add_enabled(
                compress_progress.is_none(),
                egui::Button::new("Compress for Discord"),
            )
            .clicked()
        {
            outcome = Some(CardOutcome::Action(LibraryAction::QuickCompressDiscord(
                Box::new(clip.clone()),
            )));
        }
        if ui
            .add_enabled(
                upload_progress.is_none(),
                egui::Button::new("Upload to nest.rip"),
            )
            .clicked()
        {
            outcome = Some(CardOutcome::Action(LibraryAction::UploadToNestrip(
                Box::new(clip.clone()),
            )));
        }
        ui.separator();
        if ui
            .button(RichText::new("Delete…").color(DESTRUCTIVE))
            .clicked()
        {
            outcome = Some(CardOutcome::RequestDelete(
                clip.metadata.path.clone(),
                display_title,
            ));
        }
        if outcome.is_some() {
            ui.close();
        }
    });

    if !modal_open && !more.clicked() && (card_resp.clicked() || title_clicked) {
        return Some(CardOutcome::Action(LibraryAction::OpenInEditor(Box::new(
            clip.clone(),
        ))));
    }
    outcome
}

/// Compute exact center-crop UV rectangle so any source texture aspect ratio fills a container of
/// `target_aspect` (e.g. `16.0 / 9.0`) cleanly without stretching or distortion.
pub fn compute_cover_uv(tex_size: [usize; 2], target_aspect: f32) -> Rect {
    if tex_size[0] == 0 || tex_size[1] == 0 || !target_aspect.is_finite() || target_aspect <= 0.0 {
        return Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    }

    let src_aspect = tex_size[0] as f32 / tex_size[1] as f32;
    if (src_aspect - target_aspect).abs() < 1e-3 {
        return Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    }

    if src_aspect > target_aspect {
        let crop_w = target_aspect / src_aspect;
        let inset_x = (1.0 - crop_w) * 0.5;
        Rect::from_min_max(Pos2::new(inset_x, 0.0), Pos2::new(1.0 - inset_x, 1.0))
    } else {
        let crop_h = src_aspect / target_aspect;
        let inset_y = (1.0 - crop_h) * 0.5;
        Rect::from_min_max(Pos2::new(0.0, inset_y), Pos2::new(1.0, 1.0 - inset_y))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DerivedClipKind {
    Trim,
    Discord,
}

fn detect_derived_kind(stem: &str) -> Option<DerivedClipKind> {
    let mut cur = stem.trim().to_string();
    loop {
        let stripped = strip_numeric_counter_suffix(&cur);
        for suffix in [
            "_discord",
            "-discord",
            "_compressed",
            "-compressed",
            "_10mb",
            "-10mb",
        ] {
            if strip_suffix_ignore_ascii_case(&stripped, suffix).is_some() {
                return Some(DerivedClipKind::Discord);
            }
        }
        for suffix in ["_trim", "-trim"] {
            if strip_suffix_ignore_ascii_case(&stripped, suffix).is_some() {
                return Some(DerivedClipKind::Trim);
            }
        }
        if stripped == cur {
            break;
        }
        cur = stripped;
    }
    None
}

/// Format a clean, readable display title for a clip card without raw filename timestamps
/// or underscores (e.g. `"Valorant"`, `"Valorant · Discord"`, `"Dec 15, 22:10"`, or clean stem).
pub fn format_clip_title(clip: &LibraryClip) -> String {
    let stem = Path::new(&clip.metadata.filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(clip.metadata.filename.as_str())
        .trim();

    let suffix_tag = match detect_derived_kind(stem) {
        Some(DerivedClipKind::Discord) => " · Discord",
        Some(DerivedClipKind::Trim) => " · Trim",
        None => "",
    };

    if let Some(tag) = clip
        .metadata
        .game_tag
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        return format!("{tag}{suffix_tag}");
    }

    let formatted_date = || {
        clip.metadata
            .created_at_utc
            .with_timezone(&Local)
            .format("%b %d, %H:%M")
            .to_string()
    };

    if has_cliprs_timestamp_prefix(stem) {
        let remainder = clean_clip_remainder(&stem[20..]);
        if is_generic_clip_tag(&remainder) {
            return format!("{}{suffix_tag}", formatted_date());
        }
        return format!("{remainder}{suffix_tag}");
    }

    let cleaned_stem = normalize_underscores(stem);
    if is_generic_clip_tag(&cleaned_stem) {
        formatted_date()
    } else {
        cleaned_stem
    }
}

// ============================================================================
// Pure Filtering, Sorting, Tag Inference & Cache Helpers (Unit-Tested)
// ============================================================================

/// Default thumbnail cache directory (`<cache_dir>/cliprs/thumbnails`).
pub fn default_thumbnail_cache_dir() -> PathBuf {
    if let Some(base) = BaseDirs::new() {
        return base.cache_dir().join("cliprs").join("thumbnails");
    }
    std::env::temp_dir().join("cliprs").join("thumbnails")
}

/// Returns `true` when `path` is a normal visible `.mp4` or `.webm` clip file (ignoring hidden/temp `.part` files).
pub fn is_indexable_mp4(path: &Path) -> bool {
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
    if lower.ends_with(".part.mp4")
        || lower.ends_with(".compress.part.mp4")
        || lower.ends_with(".part.webm")
    {
        return false;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("webm"))
}

/// Deterministic filename-safe cache key for a clip's 320px PNG thumbnail.
pub fn thumbnail_cache_key(path: &Path, size_bytes: u64, mtime_secs: u64) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".to_string());
    let clean_stem: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    // Lightweight FNV-1a hash of the full path avoids collisions across directories.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in path.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{clean_stem}_{hash:016x}_{size_bytes}_{mtime_secs}")
}

/// Infer the game/application tag from a `cliprs` clip filename.
///
/// Recognizes `cliprs` naming patterns such as:
/// - `2026-12-15_22-00-00_Valorant.mp4` -> `Some("Valorant")`
/// - `2026-12-15_22-00-00_Counter-Strike_2-2.mp4` -> `Some("Counter-Strike 2")`
/// - `2026-12-15_22-00-00_Valorant_trim.mp4` -> `Some("Valorant")`
/// - `2026-12-15_22-00-00_Valorant_discord.mp4` -> `Some("Valorant")`
/// - `2026-12-15_22-00-00_cliprs.mp4` -> `None`
pub fn infer_game_tag_from_filename(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?.trim();
    if stem.is_empty() {
        return None;
    }

    // Check for leading `YYYY-MM-DD_HH-MM-SS_` timestamp prefix (20 bytes).
    let raw_tag = if has_cliprs_timestamp_prefix(stem) {
        &stem[20..]
    } else {
        return None;
    };

    let cleaned = clean_clip_remainder(raw_tag);
    if is_generic_clip_tag(&cleaned) {
        return None;
    }

    Some(cleaned)
}

fn clean_clip_remainder(raw: &str) -> String {
    let mut tag = raw.to_string();

    // Repeatedly strip known export/collision suffixes from the right.
    loop {
        let before = tag.clone();
        tag = strip_numeric_counter_suffix(&tag);
        for suffix in [
            "_trim",
            "-trim",
            "_discord",
            "-discord",
            "_compressed",
            "-compressed",
            "_10mb",
            "-10mb",
        ] {
            if let Some(stripped) = strip_suffix_ignore_ascii_case(&tag, suffix) {
                tag = stripped.to_string();
            }
        }
        if tag == before {
            break;
        }
    }

    normalize_underscores(&tag)
}

fn normalize_underscores(s: &str) -> String {
    s.replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_generic_clip_tag(s: &str) -> bool {
    s.is_empty()
        || s.eq_ignore_ascii_case("cliprs")
        || s.eq_ignore_ascii_case("clip")
        || s.eq_ignore_ascii_case("desktop")
        || s.eq_ignore_ascii_case("test")
}

fn has_cliprs_timestamp_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() <= 20 {
        return false;
    }
    let digits = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18];
    digits.iter().all(|&i| b[i].is_ascii_digit())
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'_'
        && b[13] == b'-'
        && b[16] == b'-'
        && b[19] == b'_'
}

fn strip_numeric_counter_suffix(s: &str) -> String {
    if let Some((prefix, num_part)) = s.rsplit_once('-') {
        if !prefix.is_empty()
            && !num_part.is_empty()
            && num_part.len() <= 3
            && num_part.bytes().all(|b| b.is_ascii_digit())
        {
            return prefix.to_string();
        }
    }
    s.to_string()
}

fn strip_suffix_ignore_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() >= suffix.len() {
        let split = s.len() - suffix.len();
        if s.is_char_boundary(split) && s[split..].eq_ignore_ascii_case(suffix) {
            return Some(&s[..split]);
        }
    }
    None
}

/// Collect a sorted, deduplicated list of detected game tags across `clips`.
pub fn available_game_tags(clips: &[LibraryClip]) -> Vec<String> {
    let mut unique = BTreeSet::new();
    for clip in clips {
        if let Some(ref tag) = clip.metadata.game_tag {
            let trimmed = tag.trim();
            if !trimmed.is_empty() {
                unique.insert(trimmed.to_string());
            }
        }
    }
    unique.into_iter().collect()
}

/// Filter `clips` by case-insensitive search query & optional game tag, then sort into indices.
pub fn filter_and_sort_clips(
    clips: &[LibraryClip],
    search_query: &str,
    selected_tag: Option<&str>,
    sort: LibrarySort,
) -> Vec<usize> {
    let query = search_query.trim().to_ascii_lowercase();
    let tag_filter = selected_tag.map(|t| t.trim()).filter(|t| !t.is_empty());

    let mut indices: Vec<usize> = clips
        .iter()
        .enumerate()
        .filter(|(_, clip)| {
            if let Some(tag) = tag_filter {
                let matches_tag = clip
                    .metadata
                    .game_tag
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(tag));
                if !matches_tag {
                    return false;
                }
            }

            if !query.is_empty() {
                let in_name = clip.metadata.filename.to_ascii_lowercase().contains(&query);
                let in_tag = clip
                    .metadata
                    .game_tag
                    .as_deref()
                    .is_some_and(|t| t.to_ascii_lowercase().contains(&query));
                if !in_name && !in_tag {
                    return false;
                }
            }

            true
        })
        .map(|(i, _)| i)
        .collect();

    indices.sort_by(|&a, &b| {
        let ca = &clips[a];
        let cb = &clips[b];
        match sort {
            LibrarySort::Newest => cb
                .metadata
                .created_at_utc
                .cmp(&ca.metadata.created_at_utc)
                .then_with(|| cb.metadata.filename.cmp(&ca.metadata.filename)),
            LibrarySort::Oldest => ca
                .metadata
                .created_at_utc
                .cmp(&cb.metadata.created_at_utc)
                .then_with(|| ca.metadata.filename.cmp(&cb.metadata.filename)),
            LibrarySort::Largest => cb
                .metadata
                .size_bytes
                .cmp(&ca.metadata.size_bytes)
                .then_with(|| cb.metadata.created_at_utc.cmp(&ca.metadata.created_at_utc)),
            LibrarySort::Longest => cb
                .probe
                .duration_secs
                .total_cmp(&ca.probe.duration_secs)
                .then_with(|| cb.metadata.created_at_utc.cmp(&ca.metadata.created_at_utc)),
        }
    });

    indices
}

// ============================================================================
// Persistent Background Thumbnail Worker
// ============================================================================

fn run_thumbnail_worker(job_rx: Receiver<ThumbJob>, res_tx: Sender<ThumbResult>) {
    while let Ok(job) = job_rx.recv() {
        let image = load_or_extract_thumbnail(&job.clip_path, &job.thumb_path, job.seek_secs);
        let _ = res_tx.send(ThumbResult {
            cache_key: job.cache_key,
            thumb_path: job.thumb_path,
            image,
        });
        job.ctx.request_repaint();
    }
}

fn load_or_extract_thumbnail(
    clip_path: &Path,
    thumb_path: &Path,
    seek_secs: f64,
) -> Option<ColorImage> {
    if !thumb_path.is_file() {
        if let Err(err) = extract_thumbnail(clip_path, thumb_path, seek_secs, THUMBNAIL_MAX_WIDTH) {
            tracing::debug!(
                clip = %clip_path.display(),
                error = %err,
                "failed to extract 320px PNG thumbnail"
            );
            return None;
        }
    }

    match image::open(thumb_path) {
        Ok(dyn_img) => {
            let rgba = dyn_img.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
        }
        Err(err) => {
            // Corrupt cached PNG: remove and retry extraction once.
            tracing::debug!(
                thumb = %thumb_path.display(),
                error = %err,
                "cached thumbnail unreadable; regenerating"
            );
            let _ = fs::remove_file(thumb_path);
            extract_thumbnail(clip_path, thumb_path, seek_secs, THUMBNAIL_MAX_WIDTH).ok()?;
            let rgba = image::open(thumb_path).ok()?.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::ui::theme::BG_CANVAS;
    use chrono::{TimeZone, Utc};
    use cliprs_common::VideoCodec;
    use egui::RawInput;

    use super::*;
    use crate::ui::theme::apply_cliprs_theme;

    fn mock_clip(
        filename: &str,
        tag: Option<&str>,
        created_ts: i64,
        size_bytes: u64,
        duration_secs: f64,
    ) -> LibraryClip {
        let path = PathBuf::from("/clips").join(filename);
        let probe = ClipProbe {
            duration_secs,
            width: 1920,
            height: 1080,
            fps: 60.0,
            video_codec: VideoCodec::H264,
            keyframe_timestamps_secs: vec![0.0, 2.0, 4.0],
            audio_tracks: Vec::new(),
            size_bytes,
            fast_start: true,
            video_sample_count: 1800,
        };
        let metadata = ClipMetadata {
            id: filename.to_string(),
            path: path.clone(),
            filename: filename.to_string(),
            created_at_utc: Utc.timestamp_opt(created_ts, 0).unwrap(),
            duration_secs,
            width: 1920,
            height: 1080,
            size_bytes,
            game_tag: tag.map(ToOwned::to_owned),
            audio_tracks: Vec::new(),
            thumbnail_path: None,
        };
        LibraryClip {
            metadata,
            probe,
            cache_key: thumbnail_cache_key(&path, size_bytes, created_ts as u64),
            thumbnail_path: PathBuf::from("/tmp/thumb.png"),
            thumbnail_state: ThumbnailState::Pending,
        }
    }

    #[test]
    fn clip_menu_opens_without_starting_playback_and_requests_confirmation() {
        use egui::{Event, Modifiers, PointerButton, RawInput};
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);
        let clip = mock_clip("test.mp4", None, 0, 100, 4.0);
        let render = |events| {
            let mut outcome = None;
            let mut output = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    outcome = render_clip_card(ui, &clip, None, 320.0, None, None, false);
                },
            );
            output.textures_delta.clear();
            (output.shapes, outcome)
        };
        let click = |pos| {
            let button = |pressed| Event::PointerButton {
                pos,
                pressed,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            };
            render(vec![Event::PointerMoved(pos), button(true)]);
            render(vec![button(false)]).1
        };
        render(vec![]);
        assert!(click(Pos2::new(305.0, 199.0)).is_none());
        let (shapes, _) = render(vec![]);
        let delete = shapes
            .iter()
            .find_map(|s| match &s.shape {
                Shape::Text(text) if text.galley.text() == "Delete…" => {
                    Some(s.shape.visual_bounding_rect().center())
                }
                _ => None,
            })
            .expect("delete action in clip menu");
        assert!(
            matches!(click(delete), Some(CardOutcome::RequestDelete(path,_)) if path==clip.metadata.path)
        );
    }

    #[test]
    fn infers_game_tags_from_cliprs_filenames() {
        assert_eq!(
            infer_game_tag_from_filename(Path::new("2026-12-15_22-00-00_Valorant.mp4")),
            Some("Valorant".to_string())
        );
        assert_eq!(
            infer_game_tag_from_filename(Path::new("2026-12-15_22-00-00_Counter-Strike_2-2.mp4")),
            Some("Counter-Strike 2".to_string())
        );
        assert_eq!(
            infer_game_tag_from_filename(Path::new("2026-12-15_22-00-00_Valorant_trim-3.mp4")),
            Some("Valorant".to_string())
        );
        assert_eq!(
            infer_game_tag_from_filename(Path::new("2026-12-15_22-00-00_Apex_Legends_discord.mp4")),
            Some("Apex Legends".to_string())
        );
        assert_eq!(
            infer_game_tag_from_filename(Path::new("2026-12-15_22-00-00_cliprs.mp4")),
            None
        );
        assert_eq!(
            infer_game_tag_from_filename(Path::new("random_video.mp4")),
            None
        );
    }

    #[test]
    fn filters_by_search_and_tag_and_sorts_accurately() {
        let clips = vec![
            mock_clip(
                "2026-12-15_20-00-00_Valorant.mp4",
                Some("Valorant"),
                1_700_000_100,
                15_000_000,
                30.0,
            ),
            mock_clip(
                "2026-12-15_21-00-00_CS2.mp4",
                Some("CS2"),
                1_700_000_300,
                40_000_000,
                15.0,
            ),
            mock_clip(
                "2026-12-15_22-00-00_Valorant_ace.mp4",
                Some("Valorant"),
                1_700_000_200,
                8_000_000,
                60.0,
            ),
            mock_clip(
                "2026-12-15_23-00-00_cliprs.mp4",
                None,
                1_700_000_400,
                25_000_000,
                20.0,
            ),
        ];

        assert_eq!(available_game_tags(&clips), vec!["CS2", "Valorant"]);

        // Newest first
        assert_eq!(
            filter_and_sort_clips(&clips, "", None, LibrarySort::Newest),
            vec![3, 1, 2, 0]
        );
        // Oldest first
        assert_eq!(
            filter_and_sort_clips(&clips, "", None, LibrarySort::Oldest),
            vec![0, 2, 1, 3]
        );
        // Largest first
        assert_eq!(
            filter_and_sort_clips(&clips, "", None, LibrarySort::Largest),
            vec![1, 3, 0, 2]
        );
        // Longest first
        assert_eq!(
            filter_and_sort_clips(&clips, "", None, LibrarySort::Longest),
            vec![2, 0, 3, 1]
        );

        // Tag filter (case-insensitive)
        assert_eq!(
            filter_and_sort_clips(&clips, "", Some("valorant"), LibrarySort::Newest),
            vec![2, 0]
        );

        // Search matching filename & tag case-insensitively
        assert_eq!(
            filter_and_sort_clips(&clips, "ACE", None, LibrarySort::Newest),
            vec![2]
        );
        assert_eq!(
            filter_and_sort_clips(&clips, "cs2", None, LibrarySort::Newest),
            vec![1]
        );
        assert_eq!(
            filter_and_sort_clips(&clips, "valorant", Some("CS2"), LibrarySort::Newest),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn thumbnail_cache_key_is_deterministic_and_sensitive_to_changes() {
        let p = Path::new("/Users/test/Videos/cliprs/2026-12-15_20-00-00_Valorant.mp4");
        let k1 = thumbnail_cache_key(p, 1024, 100);
        let k2 = thumbnail_cache_key(p, 1024, 100);
        let k3 = thumbnail_cache_key(p, 2048, 100);
        let k4 = thumbnail_cache_key(
            Path::new("/other/2026-12-15_20-00-00_Valorant.mp4"),
            1024,
            100,
        );
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
    }

    #[test]
    fn remove_clip_by_path_updates_clips_count_pending_delete_and_tag_filter() {
        let mut library = ClipLibrary::new();
        let val_clip = mock_clip(
            "2026-12-15_20-00-00_Valorant.mp4",
            Some("Valorant"),
            1_700_000_100,
            15_000_000,
            30.0,
        );
        let cs_clip = mock_clip(
            "2026-12-15_21-00-00_CS2.mp4",
            Some("CS2"),
            1_700_000_200,
            20_000_000,
            15.0,
        );
        let val_path = val_clip.metadata.path.clone();
        let val_key = val_clip.cache_key.clone();
        let cs_path = cs_clip.metadata.path.clone();

        library.clips = vec![val_clip.clone(), cs_clip];
        library.pending_scan_clips = vec![val_clip];
        library.requested_thumbs.insert(val_key.clone());
        library.selected_tag = Some("Valorant".to_string());
        library.pending_delete = Some((val_path.clone(), "Valorant".to_string()));

        assert_eq!(library.clip_count(), 2);

        library.remove_clip_by_path(&val_path);

        assert_eq!(library.clip_count(), 1);
        assert!(library.find_by_path(&val_path).is_none());
        assert!(library.find_by_path(&cs_path).is_some());
        assert!(library.pending_scan_clips.is_empty());
        assert!(!library.requested_thumbs.contains(&val_key));
        assert!(library.pending_delete.is_none());
        assert!(library.selected_tag.is_none());
    }

    #[test]
    fn formats_readable_clip_titles() {
        let tagged = mock_clip(
            "2026-12-15_22-10-00_Valorant.mp4",
            Some("Valorant"),
            1_700_000_100,
            1_600_000,
            12.0,
        );
        assert_eq!(format_clip_title(&tagged), "Valorant");

        let discord = mock_clip(
            "2026-12-15_22-10-00_Valorant_discord.mp4",
            Some("Valorant"),
            1_700_000_100,
            8_000_000,
            12.0,
        );
        assert_eq!(format_clip_title(&discord), "Valorant · Discord");

        let trimmed = mock_clip(
            "2026-12-15_22-10-00_Counter-Strike_2_trim-2.mp4",
            Some("Counter-Strike 2"),
            1_700_000_100,
            5_000_000,
            8.0,
        );
        assert_eq!(format_clip_title(&trimmed), "Counter-Strike 2 · Trim");

        let generic = mock_clip(
            "2026-12-15_22-10-00_cliprs.mp4",
            None,
            1_700_000_100,
            2_000_000,
            10.0,
        );
        let expected_local_date = generic
            .metadata
            .created_at_utc
            .with_timezone(&Local)
            .format("%b %d, %H:%M")
            .to_string();
        assert_eq!(format_clip_title(&generic), expected_local_date);

        let custom = mock_clip(
            "my_insane__clutch_1v5.mp4",
            None,
            1_700_000_100,
            3_000_000,
            15.0,
        );
        assert_eq!(format_clip_title(&custom), "my insane clutch 1v5");
    }

    #[test]
    fn computes_16_by_9_cover_uv_without_distortion() {
        // Exact 16:9 -> full UV
        let exact = compute_cover_uv([1920, 1080], TARGET_THUMB_ASPECT);
        assert_eq!(exact, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)));

        // Ultrawide 2560x1080 -> symmetrical horizontal center crop
        let ultra = compute_cover_uv([2560, 1080], TARGET_THUMB_ASPECT);
        assert!((ultra.min.x - 0.125).abs() < 1e-4);
        assert!((ultra.max.x - 0.875).abs() < 1e-4);
        assert_eq!(ultra.min.y, 0.0);
        assert_eq!(ultra.max.y, 1.0);
        let ultra_eff_aspect = (ultra.width() * 2560.0) / (ultra.height() * 1080.0);
        assert!((ultra_eff_aspect - TARGET_THUMB_ASPECT).abs() < 1e-4);

        // 4:3 (1280x960) -> symmetrical vertical center crop
        let four_three = compute_cover_uv([1280, 960], TARGET_THUMB_ASPECT);
        assert_eq!(four_three.min.x, 0.0);
        assert_eq!(four_three.max.x, 1.0);
        assert!((four_three.min.y - 0.125).abs() < 1e-4);
        assert!((four_three.max.y - 0.875).abs() < 1e-4);
        let ft_eff_aspect = (four_three.width() * 1280.0) / (four_three.height() * 960.0);
        assert!((ft_eff_aspect - TARGET_THUMB_ASPECT).abs() < 1e-4);

        // Vertical 9:16 (1080x1920) -> vertical center crop matching 16:9
        let portrait = compute_cover_uv([1080, 1920], TARGET_THUMB_ASPECT);
        assert_eq!(portrait.min.x, 0.0);
        assert_eq!(portrait.max.x, 1.0);
        let port_eff_aspect = (portrait.width() * 1080.0) / (portrait.height() * 1920.0);
        assert!((port_eff_aspect - TARGET_THUMB_ASPECT).abs() < 1e-4);

        // Degenerate dimensions safely return full UV
        assert_eq!(
            compute_cover_uv([0, 1080], TARGET_THUMB_ASPECT),
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
        );
        assert_eq!(
            compute_cover_uv([1920, 0], TARGET_THUMB_ASPECT),
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
        );
    }

    #[test]
    fn grid_layout_fits_cleanly_across_target_viewports() {
        for (avail, expected_cols) in [(776.0, 2usize), (891.0, 3), (1231.0, 4), (1391.0, 5)] {
            let (cols, card_w) = compute_grid_layout(avail);
            assert_eq!(cols, expected_cols, "avail={avail}");
            let used = cols as f32 * card_w + (cols - 1) as f32 * GRID_GAP;
            assert!(
                used <= avail,
                "grid overflowed: used={used} > avail={avail}"
            );
            assert!(card_w >= GRID_MIN_CARD_WIDTH);
        }
    }

    #[test]
    fn headless_smoke_renders_library_states_without_panics() {
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        let mut library = ClipLibrary::new();
        let output_dir = PathBuf::from("/clips");

        // 1. Empty state
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 800.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input.clone(), |ui| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_CANVAS))
                .show(ui, |ui| {
                    let _ = library.show(ui, "F8", &output_dir, ActiveClipJobs::default());
                });
        });
        assert!(!out.shapes.is_empty());
        out.textures_delta.clear();

        // 2. Populated grid + compressing clip + uploading clip + delete modal
        let clip_a = mock_clip(
            "2026-12-15_22-10-00_Valorant.mp4",
            Some("Valorant"),
            1_700_000_200,
            4_500_000,
            24.0,
        );
        let clip_b = mock_clip(
            "2026-12-15_22-15-00_cliprs.mp4",
            None,
            1_700_000_300,
            1_600_000,
            3.0,
        );
        let compress_path = clip_a.metadata.path.clone();
        let upload_path = clip_b.metadata.path.clone();
        library.clips = vec![clip_a, clip_b];
        library.pending_delete = Some((compress_path.clone(), "Valorant".to_string()));

        let mut out2 = ctx.run_ui(input.clone(), |ui| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_CANVAS))
                .show(ui, |ui| {
                    let _ = library.show(
                        ui,
                        "F8",
                        &output_dir,
                        ActiveClipJobs {
                            compressing: Some((&compress_path, 0.45)),
                            uploading: Some((&upload_path, 0.62)),
                        },
                    );
                });
        });
        assert!(!out2.shapes.is_empty());
        out2.textures_delta.clear();

        // 3. Filtered empty state
        library.pending_delete = None;
        library.search_query = "nonexistent-game".to_string();
        let mut out3 = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_CANVAS))
                .show(ui, |ui| {
                    let _ = library.show(ui, "F8", &output_dir, ActiveClipJobs::default());
                });
        });
        assert!(!out3.shapes.is_empty());
        out3.textures_delta.clear();
    }

    #[test]
    fn formats_library_stats_and_updates_clip_in_place_on_rename() {
        assert_eq!(format_library_stats(1, 1_677_721), "1 clip · 1.6 MB");
        assert_eq!(format_library_stats(3, 4_823_449), "3 clips · 4.6 MB");

        let mut library = ClipLibrary::new();
        let orig = mock_clip(
            "2026-12-15_22-10-00_Valorant.mp4",
            Some("Valorant"),
            1_700_000_200,
            4_500_000,
            24.0,
        );
        let old_path = orig.metadata.path.clone();
        let new_path = PathBuf::from("/clips/insane_clutch.mp4");
        library.clips = vec![orig];
        library.focus_search();
        assert!(library.focus_search_next_frame);
        assert_eq!(library.total_size_bytes(), 4_500_000);

        let updated = library
            .apply_renamed_clip(&old_path, &new_path)
            .expect("renamed clip");
        assert_eq!(updated.metadata.path, new_path);
        assert_eq!(updated.metadata.filename, "insane_clutch.mp4");
        assert!(library.find_by_path(&old_path).is_none());
        assert!(library.find_by_path(&new_path).is_some());
    }

    #[test]
    fn indexes_mp4_and_webm_while_ignoring_temp_part_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mp4 = dir.path().join("clip.mp4");
        let webm = dir.path().join("clip.webm");
        let part_mp4 = dir.path().join("clip.part.mp4");
        let part_webm = dir.path().join("clip.part.webm");
        let dot_webm = dir.path().join(".clip.webm");
        for p in [&mp4, &webm, &part_mp4, &part_webm, &dot_webm] {
            fs::write(p, b"x").expect("write dummy");
        }
        assert!(is_indexable_mp4(&mp4));
        assert!(is_indexable_mp4(&webm));
        assert!(!is_indexable_mp4(&part_mp4));
        assert!(!is_indexable_mp4(&part_webm));
        assert!(!is_indexable_mp4(&dot_webm));
    }

    #[test]
    fn thumbnail_texture_cache_is_bounded_and_evicts_least_recently_used() {
        let ctx = Context::default();
        let make_texture = |name: &str| {
            ctx.load_texture(
                name,
                ColorImage::filled([10, 10], Color32::WHITE),
                TextureOptions::LINEAR,
            )
        };

        // Each 10x10 RGBA texture is 400 bytes; a 800-byte budget holds exactly two.
        let mut cache = ThumbnailTextureCache::new(800);
        cache.begin_frame();
        cache.insert("a".to_string(), make_texture("a"));
        cache.insert("b".to_string(), make_texture("b"));
        assert_eq!(cache.total_bytes(), 800);

        // Touch `a` in a newer frame, then insert `c`: the least-recently-used `b` is evicted.
        cache.begin_frame();
        assert!(cache.get("a").is_some());
        cache.insert("c".to_string(), make_texture("c"));
        assert!(cache.contains_key("a"));
        assert!(!cache.contains_key("b"));
        assert!(cache.contains_key("c"));
        assert_eq!(cache.total_bytes(), 800);

        // Touch `c`, insert `d`: `a` is now least-recently-used and must be evicted.
        cache.begin_frame();
        assert!(cache.get("c").is_some());
        cache.insert("d".to_string(), make_texture("d"));
        assert!(!cache.contains_key("a"));
        assert!(cache.contains_key("c"));
        assert!(cache.contains_key("d"));
        assert!(cache.total_bytes() <= 800);
    }

    #[test]
    fn thumbnail_texture_cache_stays_bounded_without_a_rendered_frame() {
        let ctx = Context::default();
        let make_texture = |name: &str| {
            ctx.load_texture(
                name,
                ColorImage::filled([10, 10], Color32::WHITE),
                TextureOptions::LINEAR,
            )
        };

        // A 400-byte budget holds one texture. Without advancing the access clock (e.g. the
        // user left the Library tab while background thumbnail results were still arriving),
        // inserting a second texture must still evict the older one.
        let mut cache = ThumbnailTextureCache::new(400);
        cache.insert("a".to_string(), make_texture("a"));
        cache.insert("b".to_string(), make_texture("b"));
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.contains_key("b"));
        assert!(cache.total_bytes() <= 400);
    }
}
