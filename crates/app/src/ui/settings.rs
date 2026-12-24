//! macOS System Settings-inspired configuration view wired to live hotkey validation, GPU encoder
//! enumeration, WASAPI/OS audio endpoint discovery, folder picking, Windows autostart, and TOML
//! persistence.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use cliprs_audio::{enumerate_audio_devices, AudioDeviceInfo, AudioDeviceList};
use cliprs_capture::{enumerate_displays, DisplayDescriptor};
use cliprs_common::{
    AppConfig, AudioCodec, AudioTrackSettings, AutoCompressMode, CaptureTarget, EncoderPreference,
    HotkeyConfig, NestripAuthMode, NestripConfig, NestripServer, OverlayConfig, OverlayPosition,
    QualityPreset, ResolutionPreset, StorageEstimate, VideoCodec, AUTO_COMPRESS_MIN_VIDEO_KBPS,
};
use cliprs_encoder::{available_encoders, EncoderDescriptor};
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, Painter, Pos2, Rect, RichText,
    ScrollArea, Sense, Shadow, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};

use crate::hotkey::{parse_hotkey, DEFAULT_SAVE_CLIP_HOTKEY};
use crate::nestrip::{NestripCredentials, NestripFileStats, NestripFolder};
use crate::platform::{copy_text_to_clipboard, open_folder_selecting};
#[cfg(target_os = "windows")]
use crate::platform::{is_start_with_windows_enabled, set_start_with_windows};
use crate::ui::components::{self, Icon};
use crate::ui::theme::{
    font_medium, font_mono, font_regular, font_semibold, format_bytes, ACCENT, BG_CONTROL,
    BG_INPUT, BG_SURFACE, BORDER_SUBTLE, CORNER_CARD, CORNER_CONTROL, CORNER_PILL, CORNER_SM,
    DESTRUCTIVE, DESTRUCTIVE_BORDER, DESTRUCTIVE_SOFT, SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_6,
    STATUS_LIVE, STATUS_WARNING, STATUS_WARNING_BORDER, STATUS_WARNING_SOFT, TEXT_MUTED,
    TEXT_PRIMARY, TEXT_SECONDARY,
};

const TOP_BAR_HEIGHT: f32 = 80.0;
const STICKY_SAVE_BAR_HEIGHT: f32 = 54.0;
const MAX_SETTINGS_WIDTH: f32 = 760.0;
const SLIDER_WIDTH: f32 = 168.0;
const VALUE_READOUT_WIDTH: f32 = 60.0;
const HOTKEY_FIELD_WIDTH: f32 = 148.0;
const HOTKEY_CLEAR_SLOT_WIDTH: f32 = 24.0;
const HOTKEY_STATUS_SLOT_WIDTH: f32 = 34.0;
const AUDIO_SUBROW_INDENT: f32 = 24.0;

/// Live `nest.rip` account and folder state displayed inside the Cloud Upload settings card.
#[derive(Debug, Clone, Default)]
pub struct NestripUiStatus {
    pub connected: bool,
    pub connecting: bool,
    pub verifying: bool,
    pub loading_folders: bool,
    pub username: Option<String>,
    pub stats: Option<NestripFileStats>,
    pub folders: Vec<NestripFolder>,
    pub last_error: Option<String>,
}

/// Lightweight general preferences that apply and persist immediately without restarting the
/// live capture or encoding pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneralPreferencesPatch {
    pub start_minimized: bool,
    pub close_to_tray: bool,
    pub play_save_chime: bool,
    pub copy_path_on_save: bool,
    pub overlay: OverlayConfig,
}

/// Result returned from [`SettingsView::show`] when the user applies changes or toggles live state.
#[derive(Clone)]
pub enum SettingsAction {
    ApplyConfig(Box<AppConfig>),
    ApplyHotkeys(HotkeyConfig),
    ApplyGeneralPreferences(GeneralPreferencesPatch),
    SaveNestripSecrets {
        client_secret: String,
        api_key: String,
    },
    NestripConnectOAuth {
        config: NestripConfig,
        client_secret: String,
    },
    NestripCancelOAuth,
    NestripVerifyApiKey {
        config: NestripConfig,
        api_key: String,
    },
    NestripRefreshAccount,
    NestripDisconnect,
    AutostartUpdated(bool),
    PreviewOverlay(OverlayPosition),
    ToastSuccess(String),
    ToastError(String),
}

impl fmt::Debug for SettingsAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |s: &str| {
            if s.is_empty() {
                "<empty>"
            } else {
                "[REDACTED]"
            }
        };
        match self {
            Self::ApplyConfig(cfg) => f.debug_tuple("ApplyConfig").field(cfg).finish(),
            Self::ApplyHotkeys(hk) => f.debug_tuple("ApplyHotkeys").field(hk).finish(),
            Self::ApplyGeneralPreferences(prefs) => f
                .debug_tuple("ApplyGeneralPreferences")
                .field(prefs)
                .finish(),
            Self::SaveNestripSecrets {
                client_secret,
                api_key,
            } => f
                .debug_struct("SaveNestripSecrets")
                .field("client_secret", &redact(client_secret))
                .field("api_key", &redact(api_key))
                .finish(),
            Self::NestripConnectOAuth {
                config,
                client_secret,
            } => f
                .debug_struct("NestripConnectOAuth")
                .field("config", config)
                .field("client_secret", &redact(client_secret))
                .finish(),
            Self::NestripCancelOAuth => f.write_str("NestripCancelOAuth"),
            Self::NestripVerifyApiKey { config, api_key } => f
                .debug_struct("NestripVerifyApiKey")
                .field("config", config)
                .field("api_key", &redact(api_key))
                .finish(),
            Self::NestripRefreshAccount => f.write_str("NestripRefreshAccount"),
            Self::NestripDisconnect => f.write_str("NestripDisconnect"),
            Self::AutostartUpdated(v) => f.debug_tuple("AutostartUpdated").field(v).finish(),
            Self::PreviewOverlay(pos) => f.debug_tuple("PreviewOverlay").field(pos).finish(),
            Self::ToastSuccess(msg) => f.debug_tuple("ToastSuccess").field(msg).finish(),
            Self::ToastError(msg) => f.debug_tuple("ToastError").field(msg).finish(),
        }
    }
}

/// Validation status for a single hotkey input box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyValidation {
    Valid,
    Unbound,
    Invalid(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Section {
    General,
    Capture,
    Audio,
    Hotkeys,
    Storage,
    Sharing,
    About,
}

const SECTIONS: [(Section, &str); 7] = [
    (Section::General, "General"),
    (Section::Capture, "Capture"),
    (Section::Audio, "Audio"),
    (Section::Hotkeys, "Hotkeys"),
    (Section::Storage, "Storage"),
    (Section::Sharing, "Sharing"),
    (Section::About, "About"),
];

pub struct SettingsView {
    section: Section,
    draft: AppConfig,
    output_dir_text: String,
    voice_chat_processes_text: String,
    game_allowlist_text: String,
    displays: Vec<DisplayDescriptor>,
    audio_devices: AudioDeviceList,
    audio_enum_error: Option<String>,
    encoders_h264: Vec<EncoderDescriptor>,
    encoders_hevc: Vec<EncoderDescriptor>,
    encoders_av1: Vec<EncoderDescriptor>,

    nestrip_client_secret: String,
    saved_nestrip_client_secret: String,
    nestrip_api_key: String,
    saved_nestrip_api_key: String,
    reveal_client_secret: bool,
    reveal_api_key: bool,
}

impl SettingsView {
    /// Initialize settings draft from the active [`AppConfig`], querying OS hardware/audio lists.
    pub fn new(active_config: &AppConfig) -> Self {
        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
        let mut draft = active_config.clone();
        #[cfg(target_os = "windows")]
        {
            draft.start_with_windows = is_start_with_windows_enabled();
        }
        let (audio_devices, audio_enum_error) = match enumerate_audio_devices() {
            Ok(list) => (list, None),
            Err(err) => (AudioDeviceList::default(), Some(err.to_string())),
        };

        let encoders_h264 = available_encoders(VideoCodec::H264);
        let encoders_hevc = available_encoders(VideoCodec::Hevc);
        let encoders_av1 = available_encoders(VideoCodec::Av1);

        let displays = enumerate_displays();
        let output_dir_text = draft.output_dir.to_string_lossy().into_owned();
        let voice_chat_processes_text =
            format_process_name_list(&draft.audio.voice_chat.process_names);
        let game_allowlist_text = format_process_name_list(&draft.capture.game_process_allowlist);
        Self {
            section: Section::General,
            draft,
            output_dir_text,
            voice_chat_processes_text,
            game_allowlist_text,
            displays,
            audio_devices,
            audio_enum_error,
            encoders_h264,
            encoders_hevc,
            encoders_av1,

            nestrip_client_secret: String::new(),
            saved_nestrip_client_secret: String::new(),
            nestrip_api_key: String::new(),
            saved_nestrip_api_key: String::new(),
            reveal_client_secret: false,
            reveal_api_key: false,
        }
    }

    /// Synchronize editable `nest.rip` secret inputs with the persisted credentials store.
    pub fn sync_nestrip_credentials(&mut self, creds: &NestripCredentials) {
        self.nestrip_client_secret = creds.client_secret.clone();
        self.saved_nestrip_client_secret = creds.client_secret.clone();
        self.nestrip_api_key = creds.api_key.clone();
        self.saved_nestrip_api_key = creds.api_key.clone();
    }

    /// Synchronize only the `nest.rip` config section without discarding unrelated draft edits.
    pub fn sync_nestrip_config(&mut self, cfg: &NestripConfig) {
        self.draft.nestrip = cfg.clone();
    }

    /// Synchronize only the hotkeys section (e.g. after instant live apply or OS rollback) without
    /// discarding unrelated draft edits.
    pub fn sync_hotkeys(&mut self, hotkeys: &HotkeyConfig) {
        self.draft.hotkeys = hotkeys.clone();
    }

    /// Synchronize the draft's microphone mute state when toggled externally via global hotkey.
    pub fn sync_mic_muted(&mut self, muted: bool) {
        self.draft.audio.microphone.muted = muted;
    }

    /// Reset editable draft fields back to `active_config`.
    pub fn reset_from(&mut self, active_config: &AppConfig) {
        self.draft = active_config.clone();
        #[cfg(target_os = "windows")]
        {
            self.draft.start_with_windows = is_start_with_windows_enabled();
        }
        self.output_dir_text = self.draft.output_dir.to_string_lossy().into_owned();
        self.voice_chat_processes_text =
            format_process_name_list(&self.draft.audio.voice_chat.process_names);
        self.game_allowlist_text =
            format_process_name_list(&self.draft.capture.game_process_allowlist);
        self.nestrip_client_secret = self.saved_nestrip_client_secret.clone();
        self.nestrip_api_key = self.saved_nestrip_api_key.clone();
    }

    /// Alias for [`Self::reset_from`] synchronizing the draft state from the active config.
    pub fn sync_from_config(&mut self, active_config: &AppConfig) {
        self.reset_from(active_config);
    }

    /// Refresh OS audio endpoints and available video encoders.
    pub fn refresh_hardware(&mut self) {
        match enumerate_audio_devices() {
            Ok(list) => {
                self.audio_devices = list;
                self.audio_enum_error = None;
            }
            Err(err) => {
                self.audio_enum_error = Some(err.to_string());
            }
        }
        self.displays = enumerate_displays();
        self.encoders_h264 = available_encoders(VideoCodec::H264);
        self.encoders_hevc = available_encoders(VideoCodec::Hevc);
        self.encoders_av1 = available_encoders(VideoCodec::Av1);
    }

    fn current_codec_encoders(&self) -> &[EncoderDescriptor] {
        match self.draft.encoder.codec {
            VideoCodec::H264 => &self.encoders_h264,
            VideoCodec::Hevc => &self.encoders_hevc,
            VideoCodec::Av1 => &self.encoders_av1,
        }
    }

    pub(super) fn open_sharing(&mut self) {
        self.section = Section::Sharing;
    }
    pub fn show(
        &mut self,
        ui: &mut Ui,
        active_config: &AppConfig,
        config_path: &Path,
        nestrip_status: &NestripUiStatus,
    ) -> Vec<SettingsAction> {
        let mut actions = Vec::new();

        // Keep PathBuf & process lists synced from text fields before validation/dirty check.
        self.draft.output_dir = PathBuf::from(self.output_dir_text.trim());
        self.draft.audio.voice_chat.process_names =
            parse_process_name_list(&self.voice_chat_processes_text);
        self.draft.capture.game_process_allowlist =
            parse_process_name_list(&self.game_allowlist_text);

        let validation_err = validate_settings_draft(&self.draft).err();
        let config_dirty = &self.draft != active_config;
        let secrets_dirty = self.nestrip_client_secret != self.saved_nestrip_client_secret
            || self.nestrip_api_key != self.saved_nestrip_api_key;
        let is_dirty = config_dirty || secrets_dirty;

        let show_sticky_bar = is_dirty || validation_err.is_some();

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let side_pad = ((ui.available_width() - MAX_SETTINGS_WIDTH) * 0.5).max(SPACE_6);
            let width = ui.available_width() - 2.0 * side_pad;
            ui.horizontal_top(|ui| {
                ui.add_space(side_pad);
                ui.allocate_ui_with_layout(
                    Vec2::new(width, TOP_BAR_HEIGHT),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.label(RichText::new("Settings").font(font_semibold(22.0)));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if components::segmented_control(
                                ui,
                                "settings_sections",
                                &mut self.section,
                                &SECTIONS,
                            ) {
                                components::cancel_hotkey_recording(ui.ctx());
                            }
                        });
                    },
                );
            });

            let scroll_max_h = if show_sticky_bar {
                (ui.available_height() - STICKY_SAVE_BAR_HEIGHT).max(120.0)
            } else {
                ui.available_height().max(120.0)
            };

            ScrollArea::vertical()
                .id_salt(("settings_scroll_area", self.section))
                .max_height(scroll_max_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let avail_w = ui.available_width();
                    let col_w = (avail_w - SPACE_6 * 2.0).clamp(320.0, MAX_SETTINGS_WIDTH);
                    let side_pad = ((avail_w - col_w) * 0.5).max(SPACE_6);

                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(side_pad);

                        ui.allocate_ui_with_layout(
                            Vec2::new(col_w, 0.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_width(col_w);
                                ui.spacing_mut().item_spacing.y = 0.0;

                                match self.section {
                                    Section::General => self.render_general_group(ui, &mut actions),
                                    Section::Capture => self.render_capture_encoder_group(ui),
                                    Section::Audio => self.render_audio_tracks_group(ui),
                                    Section::Hotkeys => self.render_hotkeys_group(ui, &mut actions),
                                    Section::Storage => {
                                        self.render_storage_group(ui, active_config, &mut actions)
                                    }
                                    Section::Sharing => self.render_cloud_upload_group(
                                        ui,
                                        nestrip_status,
                                        &mut actions,
                                    ),
                                    Section::About => {
                                        self.render_about_diagnostics_group(ui, &mut actions);
                                        ui.add_space(SPACE_4);
                                        ui.horizontal(|ui| {
                                            ui.label(crate::ui::theme::text_secondary(
                                                "Configuration",
                                            ));
                                            render_truncated_mono_path(
                                                ui,
                                                &config_path.display().to_string(),
                                                ui.available_width(),
                                            );
                                        });
                                    }
                                }
                            },
                        );
                    });
                    ui.add_space(SPACE_6 + SPACE_2);
                });

            if show_sticky_bar {
                self.render_sticky_save_bar(
                    ui,
                    active_config,
                    config_dirty,
                    secrets_dirty,
                    validation_err.as_deref(),
                    &mut actions,
                );
            }
        });

        actions
    }

    fn render_sticky_save_bar(
        &mut self,
        ui: &mut Ui,
        active_config: &AppConfig,
        config_dirty: bool,
        secrets_dirty: bool,
        validation_err: Option<&str>,
        actions: &mut Vec<SettingsAction>,
    ) {
        let full_w = ui.available_width().max(320.0);
        let (bar_rect, _) =
            ui.allocate_exact_size(Vec2::new(full_w, STICKY_SAVE_BAR_HEIGHT), Sense::hover());

        if ui.is_rect_visible(bar_rect) {
            let painter = ui.painter();
            painter.rect_filled(bar_rect, CornerRadius::ZERO, BG_SURFACE);
            painter.hline(
                bar_rect.left()..=bar_rect.right(),
                bar_rect.top() + 0.5,
                Stroke::new(1.0, STATUS_WARNING_BORDER),
            );
        }

        let col_w = (full_w - SPACE_6 * 2.0).clamp(280.0, MAX_SETTINGS_WIDTH);
        let side_pad = ((full_w - col_w) * 0.5).max(SPACE_6);
        let inner_rect = Rect::from_min_max(
            Pos2::new(bar_rect.left() + side_pad, bar_rect.top()),
            Pos2::new(
                (bar_rect.right() - side_pad).max(bar_rect.left() + side_pad + 80.0),
                bar_rect.bottom(),
            ),
        );

        ui.scope_builder(
            UiBuilder::new()
                .max_rect(inner_rect)
                .layout(Layout::right_to_left(Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;

                if ui
                    .add_enabled_ui(validation_err.is_none(), |ui| {
                        components::primary_button(ui, Some(Icon::Check), "Save & Apply")
                    })
                    .inner
                    .on_hover_text("Save pending settings to config.toml and apply immediately")
                    .clicked()
                {
                    if secrets_dirty {
                        actions.push(SettingsAction::SaveNestripSecrets {
                            client_secret: self.nestrip_client_secret.clone(),
                            api_key: self.nestrip_api_key.clone(),
                        });
                    }
                    if config_dirty {
                        actions.push(SettingsAction::ApplyConfig(Box::new(self.draft.clone())));
                    }
                }

                if components::ghost_button(ui, None, "Revert")
                    .on_hover_text("Discard unsaved changes")
                    .clicked()
                {
                    self.reset_from(active_config);
                }

                let left_rect = ui.available_rect_before_wrap();
                ui.scope_builder(
                    UiBuilder::new()
                        .max_rect(left_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        if let Some(err) = validation_err {
                            render_validation_error_pill(ui, err, ui.available_width());
                            return;
                        }
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::new(12.0, 16.0), Sense::hover());
                        components::status_dot(
                            ui.painter(),
                            dot_rect.center(),
                            STATUS_WARNING,
                            true,
                        );
                        ui.label(
                            RichText::new("You have unsaved changes")
                                .font(font_medium(13.0))
                                .color(TEXT_PRIMARY),
                        );
                    },
                );
            },
        );
    }

    fn render_general_group(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        let mut prefs_changed = false;
        components::settings_group(ui, "General", None, |ui| {
            components::settings_row(
                ui,
                "Replay buffer",
                Some(if self.draft.uses_portal() {
                    "Games only lets you pick a game window manually."
                } else {
                    "Games only stops capture when you switch away."
                }),
                |ui| {
                    let _ = components::segmented_control(
                        ui,
                        "replay_mode",
                        &mut self.draft.clip_everything,
                        &[(false, "Games only"), (true, "Clip everything")],
                    );
                },
            );
            components::settings_divider(ui);

            components::settings_row(ui, "Include mouse cursor", None, |ui| {
                let _ = components::toggle_switch(ui, &mut self.draft.capture.capture_cursor);
            });
            components::settings_divider(ui);

            #[cfg(target_os = "windows")]
            {
                let autostart_desc = "Launch cliprs silently when you sign in";
                components::settings_row(ui, "Start with Windows", Some(autostart_desc), |ui| {
                    if components::toggle_switch(ui, &mut self.draft.start_with_windows).changed() {
                        match set_start_with_windows(self.draft.start_with_windows) {
                            Ok(()) => {
                                actions.push(SettingsAction::AutostartUpdated(
                                    self.draft.start_with_windows,
                                ));
                            }
                            Err(err) => {
                                self.draft.start_with_windows = is_start_with_windows_enabled();
                                actions.push(SettingsAction::ToastError(format!(
                                    "Failed to update Windows autostart: {err}"
                                )));
                            }
                        }
                    }
                });
                components::settings_divider(ui);
            }
            #[cfg(not(target_os = "linux"))]
            {
                components::settings_row(ui, "Start minimized", None, |ui| {
                    if components::toggle_switch(ui, &mut self.draft.start_minimized).changed() {
                        prefs_changed = true;
                    }
                });
                components::settings_divider(ui);

                components::settings_row(ui, "Keep recording when the window closes", None, |ui| {
                    if components::toggle_switch(ui, &mut self.draft.close_to_tray).changed() {
                        prefs_changed = true;
                    }
                });
                components::settings_divider(ui);
            }
            components::settings_row(ui, "Play a sound after saving", None, |ui| {
                if components::toggle_switch(ui, &mut self.draft.play_save_chime).changed() {
                    prefs_changed = true;
                }
            });
            components::settings_divider(ui);

            components::settings_row(ui, "Copy saved clips automatically", None, |ui| {
                if components::toggle_switch(ui, &mut self.draft.copy_path_on_save).changed() {
                    prefs_changed = true;
                }
            });
            components::settings_divider(ui);

            components::settings_row(ui, "Show a notification after saving", None, |ui| {
                if components::toggle_switch(ui, &mut self.draft.overlay.enabled).changed() {
                    prefs_changed = true;
                }
            });
            if self.draft.overlay.enabled {
                components::settings_divider(ui);
                components::settings_row(ui, "Notification position", None, |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    if components::secondary_button(ui, Some(Icon::Bell), "Preview")
                        .on_hover_text("Preview the live \"Clip saved\" HUD overlay in this corner")
                        .clicked()
                    {
                        actions.push(SettingsAction::PreviewOverlay(self.draft.overlay.position));
                    }
                    if components::segmented_control(
                        ui,
                        "settings_overlay_position",
                        &mut self.draft.overlay.position,
                        &[
                            (OverlayPosition::TopRight, "Top-right"),
                            (OverlayPosition::TopLeft, "Top-left"),
                            (OverlayPosition::BottomRight, "Bottom-right"),
                            (OverlayPosition::BottomLeft, "Bottom-left"),
                        ],
                    ) {
                        prefs_changed = true;
                    }
                });
            }
        });

        if prefs_changed {
            actions.push(SettingsAction::ApplyGeneralPreferences(
                GeneralPreferencesPatch {
                    start_minimized: self.draft.start_minimized,
                    close_to_tray: self.draft.close_to_tray,
                    play_save_chime: self.draft.play_save_chime,
                    copy_path_on_save: self.draft.copy_path_on_save,
                    overlay: self.draft.overlay.clone(),
                },
            ));
        }
    }

    fn render_capture_encoder_group(&mut self, ui: &mut Ui) {
        let estimate = self.draft.storage_estimate();
        let auto_advanced = self.draft.auto_compress
            && self.draft.auto_compress_options.mode == AutoCompressMode::Advanced;
        let est_ram_mib = estimate.ram_mib;
        let exceeds_cap = estimate.exceeds_ram_cap;
        let memory_desc = if exceeds_cap {
            format!("Hard RAM limit for replay buffer (est. {est_ram_mib:.1} MB · exceeds cap)")
        } else {
            format!("Hard RAM limit for replay buffer (est. {est_ram_mib:.1} MB)")
        };

        let detected = self.current_codec_encoders();
        let pref_options = [
            EncoderPreference::Auto,
            EncoderPreference::Nvenc,
            EncoderPreference::Amf,
            EncoderPreference::QuickSync,
            EncoderPreference::Software,
        ];
        // GPU vendor gating (Windows): only offer a hardware vendor family when a
        // matching GPU adapter is actually present (DXGI detection in cliprs-encoder),
        // so NVENC/AMF/QuickSync are never offered for absent GPUs. Auto, Software,
        // and the currently saved selection always remain visible.
        let vendor_present = |pref: &EncoderPreference| -> bool {
            #[cfg(target_os = "windows")]
            {
                cliprs_encoder::GpuVendorPresence::cached().is_preference_present(*pref)
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = pref;
                true
            }
        };
        let encoder_dropdown_options: Vec<(EncoderPreference, String)> = pref_options
            .into_iter()
            .filter(|pref| {
                matches!(pref, EncoderPreference::Auto | EncoderPreference::Software)
                    || *pref == self.draft.encoder.preference
                    || vendor_present(pref)
            })
            .map(|pref| (pref, encoder_preference_label(pref, detected)))
            .collect();
        let selected_encoder_label =
            encoder_preference_label(self.draft.encoder.preference, detected);

        let mut rescan_displays_requested = false;
        let mut target_options: Vec<(CaptureTarget, String)> = Vec::new();
        target_options.push((CaptureTarget::AutoGame, "Automatic display".to_string()));
        if self.displays.is_empty() {
            target_options.push((
                CaptureTarget::PrimaryMonitor,
                "Display 1 (Primary)".to_string(),
            ));
        } else {
            for disp in &self.displays {
                let target = if disp.is_primary {
                    CaptureTarget::PrimaryMonitor
                } else {
                    CaptureTarget::MonitorIndex(disp.index)
                };
                target_options.push((target, disp.label()));
            }
        }
        if let CaptureTarget::WindowHwnd(hwnd) = self.draft.capture.target {
            target_options.push((
                CaptureTarget::WindowHwnd(hwnd),
                format!("Locked window (0x{hwnd:x})"),
            ));
        } else if matches!(self.draft.capture.target, CaptureTarget::MonitorIndex(idx) if !self.displays.iter().any(|d| d.index == idx))
        {
            if let CaptureTarget::MonitorIndex(idx) = self.draft.capture.target {
                target_options.push((
                    CaptureTarget::MonitorIndex(idx),
                    format!("Display {}", idx + 1),
                ));
            }
        }
        if self.draft.capture.target == CaptureTarget::TestPattern {
            target_options.push((
                CaptureTarget::TestPattern,
                "Test pattern (synthetic)".to_string(),
            ));
        }
        let selected_target_label = target_options
            .iter()
            .find(|(t, _)| t == &self.draft.capture.target)
            .map(|(_, l)| l.clone())
            .unwrap_or_else(|| "Automatic display".to_string());

        settings_group_with_action(
            ui,
            "Capture & Encoder",
            |ui| {
                if components::ghost_button(ui, Some(Icon::Refresh), "Rescan")
                    .on_hover_text("Refresh attached displays and available hardware encoders")
                    .clicked()
                {
                    rescan_displays_requested = true;
                }
            },
            |ui| {
                if !self.draft.uses_portal() {
                    // 0. Capture source (Auto-detect game vs explicit display)
                    components::settings_row(
                        ui,
                        "Capture source",
                        Some("Choose which display to record"),
                        |ui| {
                            let drop_w = ui.available_width().clamp(180.0, 290.0);

                            let _ = components::dropdown_select(
                                ui,
                                "settings_capture_source",
                                &mut self.draft.capture.target,
                                &selected_target_label,
                                &target_options,
                                drop_w,
                            );
                        },
                    );
                    components::settings_divider(ui);

                    // 0b. Custom game allowlist (comma-separated executables/app names)
                    components::settings_row(
                        ui,
                        "Game allowlist",
                        Some("Add unrecognized games by app name or .exe, separated by commas"),
                        |ui| {
                            let field_w = ui.available_width().clamp(180.0, 290.0);
                            let _ = components::text_field(
                                ui,
                                &mut self.game_allowlist_text,
                                "e.g. MyGame.exe, HollowKnight",
                                field_w,
                                true,
                            );
                        },
                    );
                    components::settings_divider(ui);
                }
                // 0c. One-click quality preset + estimated space readout
                let active_preset = self.draft.detect_quality_preset();
                let preset_desc = if auto_advanced {
                    "Overridden by Auto-compress (Advanced) in Storage"
                } else {
                    match active_preset {
                        Some(p) => p.description(),
                        None => "Custom — manually tuned resolution, FPS, and bitrate below",
                    }
                };
                components::settings_row(ui, "Quality preset", Some(preset_desc), |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    ui.add_enabled_ui(!auto_advanced, |ui| {
                        let mut selected_preset = active_preset;
                        if components::segmented_control(
                            ui,
                            "settings_quality_preset",
                            &mut selected_preset,
                            &[
                                (Some(QualityPreset::Low), "Low"),
                                (Some(QualityPreset::Medium), "Medium"),
                                (Some(QualityPreset::High), "High"),
                                (Some(QualityPreset::Lossless), "Lossless"),
                            ],
                        ) {
                            if let Some(preset) = selected_preset {
                                self.draft.apply_quality_preset(preset);
                            }
                        }
                        if active_preset.is_none() {
                            render_mono_code_pill(ui, "Custom");
                        }
                    });
                });
                let refreshed_est = self.draft.storage_estimate();
                render_storage_estimate_strip(ui, &self.draft, &refreshed_est);
                components::settings_divider(ui);

                // 1. Replay duration
                components::settings_row(
                    ui,
                    "Replay duration",
                    Some("Seconds kept in RAM with 0 B/s disk writes (5–300)"),
                    |ui| {
                        duration_input_control(
                            ui,
                            "settings_replay_duration",
                            &mut self.draft.buffer.duration_secs,
                        );
                    },
                );
                components::settings_divider(ui);

                // 2. Memory cap
                components::settings_row(ui, "Memory cap", Some(&memory_desc), |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    let readout_color = if exceeds_cap {
                        STATUS_WARNING
                    } else {
                        TEXT_PRIMARY
                    };
                    render_mono_readout(
                        ui,
                        &format!("{} MB", self.draft.buffer.max_memory_mb),
                        readout_color,
                    );

                    let mut mem_f32 = (self.draft.buffer.max_memory_mb as f32).clamp(32.0, 512.0);
                    if components::sleek_slider(
                        ui,
                        "settings_memory_cap",
                        &mut mem_f32,
                        32.0..=512.0,
                        SLIDER_WIDTH,
                    )
                    .changed()
                    {
                        self.draft.buffer.max_memory_mb =
                            ((mem_f32 / 8.0).round() as u32 * 8).clamp(32, 512);
                    }
                });
                components::settings_divider(ui);

                // 3. Output resolution
                components::settings_row(
                    ui,
                    "Output resolution",
                    Some(if auto_advanced {
                        "Overridden by Auto-compress (Advanced) in Storage"
                    } else {
                        "GPU-scaled capture resolution, or a Custom size"
                    }),
                    |ui| {
                        ui.add_enabled_ui(!auto_advanced, |ui| {
                            resolution_input_control(
                                ui,
                                "settings_output_resolution",
                                &mut self.draft.capture.resolution,
                            );
                        });
                    },
                );
                components::settings_divider(ui);

                // 4. Frame rate
                components::settings_row(
                    ui,
                    "Frame rate",
                    Some(if auto_advanced {
                        "Overridden by Auto-compress (Advanced) in Storage"
                    } else {
                        "Target capture and encode framerate (1–240)"
                    }),
                    |ui| {
                        ui.add_enabled_ui(!auto_advanced, |ui| {
                            fps_input_control(
                                ui,
                                "settings_frame_rate",
                                &mut self.draft.capture.fps,
                            );
                        });
                    },
                );
                components::settings_divider(ui);

                // 5. Video bitrate
                components::settings_row(
                    ui,
                    "Video bitrate",
                    Some(if auto_advanced {
                        "Overridden by Auto-compress (Advanced) in Storage"
                    } else if self.draft.auto_compress {
                        match self.draft.auto_compress_options.mode {
                            AutoCompressMode::Basic => {
                                "Auto-compress (Basic) derives bitrate from the target file size"
                            }
                            AutoCompressMode::Advanced => {
                                "Auto-compress (Advanced) overrides bitrate, codec, resolution & FPS"
                            }
                        }
                    } else {
                        "Target encoder bitrate"
                    }),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        ui.add_enabled_ui(!auto_advanced, |ui| {
                            let bitrate_mbps =
                                (self.draft.encoder.bitrate_kbps / 1000).clamp(2, 60);
                            render_mono_readout(ui, &format!("{bitrate_mbps} Mbps"), TEXT_PRIMARY);

                            let mut bitrate_f32 = bitrate_mbps as f32;
                            if components::sleek_slider(
                                ui,
                                "settings_video_bitrate",
                                &mut bitrate_f32,
                                2.0..=60.0,
                                SLIDER_WIDTH,
                            )
                            .changed()
                            {
                                self.draft.encoder.bitrate_kbps =
                                    bitrate_f32.round().clamp(2.0, 60.0) as u32 * 1000;
                            }
                        });
                        if auto_advanced {
                            render_mono_code_pill(
                                ui,
                                &format!("{} kbps effective", self.draft.video_bitrate_kbps()),
                            );
                        }
                    },
                );
                components::settings_divider(ui);

                // 6. Video codec
                components::settings_row(
                    ui,
                    "Video codec",
                    Some(if auto_advanced {
                        "Overridden by Auto-compress (Advanced) in Storage"
                    } else {
                        "H.264 / HEVC export as .mp4 · AV1 exports as .webm"
                    }),
                    |ui| {
                        ui.add_enabled_ui(!auto_advanced, |ui| {
                            let _ = components::segmented_control(
                                ui,
                                "settings_video_codec",
                                &mut self.draft.encoder.codec,
                                &[
                                    (VideoCodec::H264, "H.264"),
                                    (VideoCodec::Hevc, "HEVC"),
                                    (VideoCodec::Av1, "AV1 (WebM)"),
                                ],
                            );
                        });
                    },
                );
                components::settings_divider(ui);

                // 7. Keyframe interval
                components::settings_row(
                    ui,
                    "Keyframe interval",
                    Some(if auto_advanced {
                        "Overridden by Auto-compress (Advanced) in Storage"
                    } else {
                        "How often full (IDR) keyframes are encoded"
                    }),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        ui.add_enabled_ui(!auto_advanced, |ui| {
                            let _ = components::segmented_control(
                                ui,
                                "settings_keyframe_interval",
                                &mut self.draft.encoder.keyframe_interval_secs,
                                &[(1, "1s"), (2, "2s")],
                            );
                        });
                        help_hint(ui, "Keyframes (IDR frames) are complete pictures stored independently of other frames; everything between them is stored as deltas.\n\n• Shorter interval: more keyframes → instant seeking and frame-accurate lossless trimming at finer boundaries, but larger files.\n• Longer interval: fewer keyframes → smaller files, but seeking and lossless trims snap to coarser boundaries.\n\ncliprs saves and trims clips losslessly at keyframe boundaries, so this interval caps how precise a trim can be. 1–2s is recommended for screen recording.");
                    },
                );
                components::settings_divider(ui);

                // 8. Hardware encoder
                components::settings_row(
                    ui,
                    "Hardware encoder",
                    Some("GPU MFT preference (NVENC → AMF → QuickSync)"),
                    |ui| {
                        let drop_w = ui.available_width().clamp(180.0, 290.0);
                        let _ = components::dropdown_select(
                            ui,
                            "settings_hw_encoder",
                            &mut self.draft.encoder.preference,
                            &selected_encoder_label,
                            &encoder_dropdown_options,
                            drop_w,
                        );
                    },
                );
            },
        );

        if rescan_displays_requested {
            self.displays = enumerate_displays();
            self.encoders_h264 = available_encoders(VideoCodec::H264);
            self.encoders_hevc = available_encoders(VideoCodec::Hevc);
            self.encoders_av1 = available_encoders(VideoCodec::Av1);
        }
    }

    fn render_audio_tracks_group(&mut self, ui: &mut Ui) {
        let mut rescan_requested = false;
        let audio = &mut self.draft.audio;
        #[cfg(not(target_os = "linux"))]
        let voice_chat_processes_text = &mut self.voice_chat_processes_text;
        let render_devices = &self.audio_devices.render_devices;
        let capture_devices = &self.audio_devices.capture_devices;
        let audio_error = self.audio_enum_error.as_deref();

        settings_group_with_action(
            ui,
            "Audio Tracks",
            |ui| {
                if components::ghost_button(ui, Some(Icon::Refresh), "Rescan").clicked() {
                    rescan_requested = true;
                }
            },
            |ui| {
                if let Some(err) = audio_error {
                    ui.add_space(SPACE_3);
                    render_inline_warning_banner(ui, &format!("Audio device scan warning: {err}"));
                    ui.add_space(SPACE_3);
                    components::settings_divider(ui);
                }

                // Track 1 — Game / System audio
                render_audio_track_header(
                    ui,
                    Icon::Headphones,
                    Icon::VolumeMuted,
                    "Track 1 · Game / System audio",
                    "Desktop and game render audio capture",
                    &mut audio.game_system,
                );
                render_audio_track_details(ui, audio.game_system.enabled, |ui| {
                    let enabled = audio.game_system.enabled;
                    render_device_subrow(
                        ui,
                        "settings_audio_game_device",
                        "Output device",
                        &mut audio.game_system.device_id,
                        render_devices,
                        enabled,
                    );
                    render_gain_subrow(
                        ui,
                        "settings_audio_game_gain",
                        &mut audio.game_system.gain_db,
                        enabled,
                    );
                    #[cfg(not(target_os = "linux"))]
                    render_toggle_subrow(
                        ui,
                        "Isolate active game audio only",
                        "Windows 10/11 Process Loopback",
                        &mut audio.game_only_loopback,
                        enabled,
                    );
                });
                components::settings_divider(ui);

                // Track 2 — Microphone
                render_audio_track_header(
                    ui,
                    Icon::Mic,
                    Icon::MicMuted,
                    "Track 2 · Microphone",
                    "Voice capture stored on its own audio track",
                    &mut audio.microphone,
                );
                render_audio_track_details(ui, audio.microphone.enabled, |ui| {
                    let enabled = audio.microphone.enabled;
                    render_device_subrow(
                        ui,
                        "settings_audio_mic_device",
                        "Input device",
                        &mut audio.microphone.device_id,
                        capture_devices,
                        enabled,
                    );
                    render_gain_subrow(
                        ui,
                        "settings_audio_mic_gain",
                        &mut audio.microphone.gain_db,
                        enabled,
                    );
                    render_toggle_subrow(
                        ui,
                        "RNNoise noise suppression",
                        "Real-time pure-Rust background denoising",
                        &mut audio.microphone.noise_suppression,
                        enabled,
                    );
                });
                #[cfg(not(target_os = "linux"))]
                {
                    components::settings_divider(ui);

                    // Track 3 — Voice chat isolation
                    render_audio_track_header(
                        ui,
                        Icon::Volume,
                        Icon::VolumeMuted,
                        "Track 3 · Voice chat isolation",
                        "Capture comms apps onto an independent track",
                        &mut audio.voice_chat,
                    );
                    render_audio_track_details(ui, audio.voice_chat.enabled, |ui| {
                        let enabled = audio.voice_chat.enabled;
                        render_subrow_layout(
                            ui,
                            "Process names",
                            Some("Comma-separated executables"),
                            enabled,
                            |ui| {
                                let field_w = ui.available_width().clamp(180.0, 290.0);
                                if components::text_field(
                                    ui,
                                    voice_chat_processes_text,
                                    "Discord.exe, TeamSpeak.exe",
                                    field_w,
                                    true,
                                )
                                .changed()
                                {
                                    audio.voice_chat.process_names =
                                        parse_process_name_list(voice_chat_processes_text);
                                }
                            },
                        );
                        render_gain_subrow(
                            ui,
                            "settings_audio_voice_gain",
                            &mut audio.voice_chat.gain_db,
                            enabled,
                        );
                    });
                }
            },
        );

        if rescan_requested {
            self.refresh_hardware();
        }
    }

    fn render_hotkeys_group(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        let mut reset_defaults = false;
        let mut hotkey_changed = false;
        let duplicates = detect_duplicate_hotkeys(&[
            self.draft.hotkeys.save_clip.as_str(),
            self.draft.hotkeys.toggle_recording.as_str(),
            self.draft.hotkeys.toggle_mic_mute.as_str(),
            self.draft.hotkeys.open_library.as_str(),
        ]);

        let reset_label = "Reset";
        settings_group_with_action(
            ui,
            "Hotkeys",
            |ui| {
                if components::ghost_button(ui, Some(Icon::RotateCcw), reset_label)
                    .on_hover_text(format!(
                        "Restore platform default bindings (Save clip: {DEFAULT_SAVE_CLIP_HOTKEY})"
                    ))
                    .clicked()
                {
                    reset_defaults = true;
                }
            },
            |ui| {
                if render_hotkey_settings_row(
                    ui,
                    "settings_hotkey_save_clip",
                    "Save clip",
                    "Snapshot replay buffer to MP4 (required)",
                    &mut self.draft.hotkeys.save_clip,
                    true,
                    duplicates[0],
                ) {
                    hotkey_changed = true;
                }
                components::settings_divider(ui);

                if render_hotkey_settings_row(
                    ui,
                    "settings_hotkey_toggle_recording",
                    "Toggle recording",
                    "Pause or resume background capture",
                    &mut self.draft.hotkeys.toggle_recording,
                    false,
                    duplicates[1],
                ) {
                    hotkey_changed = true;
                }
                components::settings_divider(ui);

                if render_hotkey_settings_row(
                    ui,
                    "settings_hotkey_toggle_mic_mute",
                    "Toggle mic mute",
                    "Mute or unmute microphone track",
                    &mut self.draft.hotkeys.toggle_mic_mute,
                    false,
                    duplicates[2],
                ) {
                    hotkey_changed = true;
                }
                components::settings_divider(ui);

                if render_hotkey_settings_row(
                    ui,
                    "settings_hotkey_open_library",
                    "Open library",
                    "Bring cliprs library window to front",
                    &mut self.draft.hotkeys.open_library,
                    false,
                    duplicates[3],
                ) {
                    hotkey_changed = true;
                }

                ui.add_space(SPACE_1);
                ui.label(
                    RichText::new(
                        "Click any shortcut to record and apply immediately (right-click to type). Press Esc to cancel, or Backspace / × to clear optional bindings.",
                    )
                    .font(font_regular(11.5))
                    .color(TEXT_MUTED),
                );
                #[cfg(target_os = "macos")]
                {
                    ui.add_space(SPACE_1);
                    ui.label(
                        RichText::new(
                            "On MacBooks, F1–F12 act as media keys unless Fn is held — combos like Ctrl+Shift+S or Option+K work without Fn.",
                        )
                        .font(font_regular(11.5))
                        .color(TEXT_MUTED),
                    );
                }
                ui.add_space(SPACE_3);
            },
        );

        if reset_defaults {
            components::cancel_hotkey_recording(ui.ctx());
            self.draft.hotkeys = HotkeyConfig::default();
            if self.draft.hotkeys.save_clip.trim().is_empty() {
                self.draft.hotkeys.save_clip = DEFAULT_SAVE_CLIP_HOTKEY.to_string();
            }
            hotkey_changed = true;
        }

        if hotkey_changed && validate_hotkeys_only(&self.draft.hotkeys).is_ok() {
            actions.push(SettingsAction::ApplyHotkeys(self.draft.hotkeys.clone()));
        }
    }

    fn render_storage_group(
        &mut self,
        ui: &mut Ui,
        active_config: &AppConfig,
        actions: &mut Vec<SettingsAction>,
    ) {
        components::settings_group(ui, "Storage", None, |ui| {
            // Preview the effective auto-compress behavior even while the feature is off, so the
            // row explains exactly what these options would do before the user enables them.
            let mut preview = self.draft.clone();
            preview.auto_compress = true;
            let mut hint = auto_compress_summary(&preview);
            if !self.draft.auto_compress {
                hint = format!("When enabled: {hint}");
            }

            components::settings_row(ui, "Auto-compress clips", Some(&hint), |ui| {
                let _ = components::toggle_switch(ui, &mut self.draft.auto_compress);
            });

            if self.draft.auto_compress {
                components::settings_divider(ui);
                components::settings_row(
                    ui,
                    "Compression mode",
                    Some("Basic targets a file size · Advanced sets full encoder options"),
                    |ui| {
                        let _ = components::segmented_control(
                            ui,
                            "settings_autocompress_mode",
                            &mut self.draft.auto_compress_options.mode,
                            &[
                                (AutoCompressMode::Basic, "Basic"),
                                (AutoCompressMode::Advanced, "Advanced"),
                            ],
                        );
                    },
                );
                components::settings_divider(ui);

                match self.draft.auto_compress_options.mode {
                    AutoCompressMode::Basic => {
                        components::settings_row(
                            ui,
                            "Target file size",
                            Some("Maximum saved-clip size in MB (1–10240)"),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = SPACE_2;
                                ui.label(
                                    RichText::new("MB")
                                        .font(font_regular(12.0))
                                        .color(TEXT_MUTED),
                                );
                                components::number_field_f64(
                                    ui,
                                    "settings_autocompress_target_mb",
                                    &mut self.draft.auto_compress_options.target_size_mb,
                                    1.0..=10_240.0,
                                    72.0,
                                );
                            },
                        );

                        // Recompute from the edited target so the warning is never a frame stale.
                        let mut current = self.draft.clone();
                        current.auto_compress = true;
                        if !current.auto_compress_target_reachable() {
                            ui.add_space(SPACE_2);
                            render_inline_warning_banner(
                                ui,
                                &auto_compress_target_warning(&current),
                            );
                            ui.add_space(SPACE_2);
                        } else {
                            let floor = format!(
                                "Minimum-quality floor: {AUTO_COMPRESS_MIN_VIDEO_KBPS} kbps video + {} kbps audio ≈ {} per {}s clip",
                                current.active_audio_bitrate_kbps(),
                                format_mb_compact(current.basic_auto_compress_floor_mb()),
                                current.buffer.duration_secs,
                            );
                            ui.add_space(SPACE_1);
                            ui.horizontal(|ui| {
                                ui.add_space(SPACE_1);
                                components::icon_widget(ui, Icon::Info, 13.0, TEXT_MUTED)
                                    .on_hover_text(&floor);
                                ui.label(
                                    RichText::new(floor)
                                        .font(font_regular(11.5))
                                        .color(TEXT_MUTED),
                                );
                            });
                            ui.add_space(SPACE_2);
                        }
                    }
                    AutoCompressMode::Advanced => {
                        components::settings_row(
                            ui,
                            "Codec",
                            Some("Encoder and container used for saved clips"),
                            |ui| {
                                let _ = components::segmented_control(
                                    ui,
                                    "settings_autocompress_codec",
                                    &mut self.draft.auto_compress_options.codec,
                                    &[
                                        (VideoCodec::H264, "H.264"),
                                        (VideoCodec::Hevc, "HEVC"),
                                        (VideoCodec::Av1, "AV1 (WebM)"),
                                    ],
                                );
                            },
                        );
                        components::settings_divider(ui);

                        components::settings_row(
                            ui,
                            "Video bitrate",
                            Some("Target bitrate for saved clips (500–150000 kbps)"),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = SPACE_2;
                                ui.label(
                                    RichText::new("kbps")
                                        .font(font_regular(12.0))
                                        .color(TEXT_MUTED),
                                );
                                components::number_field(
                                    ui,
                                    "settings_autocompress_bitrate",
                                    &mut self.draft.auto_compress_options.bitrate_kbps,
                                    500..=150_000,
                                    72.0,
                                );
                                let mut slider_val =
                                    ((self.draft.auto_compress_options.bitrate_kbps / 1000) as f32)
                                        .clamp(2.0, 60.0);
                                if components::sleek_slider(
                                    ui,
                                    "settings_autocompress_bitrate_slider",
                                    &mut slider_val,
                                    2.0..=60.0,
                                    SLIDER_WIDTH,
                                )
                                .changed()
                                {
                                    self.draft.auto_compress_options.bitrate_kbps =
                                        (slider_val.round() as u32).clamp(2, 60) * 1000;
                                }
                            },
                        );
                        components::settings_divider(ui);

                        components::settings_row(
                            ui,
                            "Resolution",
                            Some("Scaling applied to saved clips"),
                            |ui| {
                                resolution_input_control(
                                    ui,
                                    "settings_autocompress_resolution",
                                    &mut self.draft.auto_compress_options.resolution,
                                );
                            },
                        );
                        components::settings_divider(ui);

                        components::settings_row(
                            ui,
                            "Frame rate",
                            Some("Framerate for saved clips (1–240)"),
                            |ui| {
                                fps_input_control(
                                    ui,
                                    "settings_autocompress_fps",
                                    &mut self.draft.auto_compress_options.fps,
                                );
                            },
                        );
                        components::settings_divider(ui);

                        components::settings_row(
                            ui,
                            "Keyframe interval",
                            Some("IDR keyframe cadence; lossless trims snap to these boundaries"),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = SPACE_2;
                                let _ = components::segmented_control(
                                    ui,
                                    "settings_autocompress_keyframe_interval",
                                    &mut self.draft.auto_compress_options.keyframe_interval_secs,
                                    &[(1, "1s"), (2, "2s")],
                                );
                                help_hint(ui, "Matches the general capture keyframe setting.\n\nShorter intervals produce more keyframes (larger files, finer lossless trim boundaries); longer intervals produce smaller files with coarser trim boundaries.");
                            },
                        );
                        components::settings_divider(ui);

                        let capture_audio_kbps = self.draft.audio.bitrate_kbps;
                        components::settings_row(
                            ui,
                            "Audio bitrate",
                            Some("Optional per-track bitrate override (64–512 kbps); codec follows the container (AAC MP4 / Opus WebM)"),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = SPACE_2;
                                let mut override_audio = self
                                    .draft
                                    .auto_compress_options
                                    .audio_bitrate_kbps
                                    .is_some();
                                if components::toggle_switch(ui, &mut override_audio).changed() {
                                    self.draft.auto_compress_options.audio_bitrate_kbps =
                                        override_audio.then_some(capture_audio_kbps);
                                }
                                if let Some(kbps) =
                                    self.draft.auto_compress_options.audio_bitrate_kbps.as_mut()
                                {
                                    ui.label(
                                        RichText::new("kbps")
                                            .font(font_regular(12.0))
                                            .color(TEXT_MUTED),
                                    );
                                    components::number_field(
                                        ui,
                                        "settings_autocompress_audio_bitrate",
                                        kbps,
                                        64..=512,
                                        64.0,
                                    );
                                } else {
                                    ui.label(
                                        RichText::new(format!("{capture_audio_kbps} kbps (capture)"))
                                            .font(font_regular(11.5))
                                            .color(TEXT_MUTED),
                                    );
                                }
                            },
                        );
                        components::settings_divider(ui);

                        // Effective output summary, including the container and audio codec
                        // actually used after Advanced overrides and WebM coercion.
                        let mut current = self.draft.clone();
                        current.auto_compress = true;
                        let effective = format!(
                            "Effective: {} · {} kbps · {} · {} fps · {}s GOP · {} {} kbps → .{}",
                            current.effective_video_codec().display_label(),
                            self.draft.auto_compress_options.bitrate_kbps,
                            resolution_preset_label(self.draft.auto_compress_options.resolution),
                            self.draft.auto_compress_options.fps,
                            self.draft.auto_compress_options.keyframe_interval_secs,
                            audio_codec_label(current.effective_audio_codec()),
                            current.effective_audio_bitrate_kbps(),
                            current.effective_video_codec().container_ext(),
                        );
                        ui.add_space(SPACE_3);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = SPACE_2;
                            components::icon_widget(ui, Icon::Info, 13.0, TEXT_MUTED)
                                .on_hover_text(&effective);
                            ui.label(
                                RichText::new(effective)
                                    .font(font_mono(11.5))
                                    .color(TEXT_SECONDARY),
                            );
                        });
                        ui.add_space(SPACE_3);
                    }
                }
            }
            components::settings_divider(ui);
            components::settings_row(
                ui,
                "Clips folder",
                Some("Destination for saved clips, trims, and Discord exports"),
                |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;

                    // Rightmost: reveal / open folder icon button
                    if components::icon_button(ui, Icon::Folder, "Open clips folder", false, false)
                        .clicked()
                    {
                        let trimmed = self.output_dir_text.trim();
                        let target = if trimmed.is_empty() {
                            active_config.output_dir.clone()
                        } else {
                            PathBuf::from(trimmed)
                        };
                        let _ = std::fs::create_dir_all(&target);
                        if let Err(err) = open_folder_selecting(&target) {
                            actions.push(SettingsAction::ToastError(format!(
                                "Failed to open clips folder: {err}"
                            )));
                        }
                    }

                    // Middle: native folder picker button
                    if components::secondary_button(ui, None, "Browse…").clicked() {
                        let mut dialog = rfd::FileDialog::new();
                        let cur = PathBuf::from(self.output_dir_text.trim());
                        if cur.is_dir() {
                            dialog = dialog.set_directory(&cur);
                        }
                        if let Some(picked) = dialog.pick_folder() {
                            self.output_dir_text = picked.to_string_lossy().into_owned();
                            self.draft.output_dir = picked;
                        }
                    }

                    // Path input field filling remaining right-column space cleanly
                    let field_w = ui.available_width().clamp(140.0, 280.0);
                    let resp = components::text_field(
                        ui,
                        &mut self.output_dir_text,
                        "Choose folder for saved clips",
                        field_w,
                        true,
                    );
                    if resp.changed() {
                        self.draft.output_dir = PathBuf::from(self.output_dir_text.trim());
                    }
                    if !self.output_dir_text.trim().is_empty() {
                        resp.on_hover_text(self.output_dir_text.trim());
                    }
                },
            );
        });
    }

    fn render_cloud_upload_group(
        &mut self,
        ui: &mut Ui,
        nestrip_status: &NestripUiStatus,
        actions: &mut Vec<SettingsAction>,
    ) {
        components::settings_group(ui, "Cloud upload (nest.rip)", None, |ui| {
            // 1. Account status row + inline error banner
            self.render_nestrip_account_row(ui, nestrip_status, actions);
            if let Some(ref err) = nestrip_status.last_error {
                render_inline_error_banner(ui, err);
                ui.add_space(SPACE_3);
            }
            components::settings_divider(ui);

            // 2. Authentication mode (OAuth 2.0 / API Key)
            components::settings_row(
                ui,
                "Authentication",
                Some("OAuth 2.0 browser sign-in or direct API key"),
                |ui| {
                    let _ = components::segmented_control(
                        ui,
                        "settings_nestrip_auth_mode",
                        &mut self.draft.nestrip.auth_mode,
                        &[
                            (NestripAuthMode::OAuth, "OAuth 2.0"),
                            (NestripAuthMode::ApiKey, "API Key"),
                        ],
                    );
                },
            );
            components::settings_divider(ui);

            // 3. Server environment (Production / Beta)
            components::settings_row(ui, "Server", Some("nest.rip API environment"), |ui| {
                let _ = components::segmented_control(
                    ui,
                    "settings_nestrip_server",
                    &mut self.draft.nestrip.server,
                    &[
                        (NestripServer::Production, "Production"),
                        (NestripServer::Beta, "Beta"),
                    ],
                );
            });
            components::settings_divider(ui);

            // 4. Mode-specific credentials rows
            match self.draft.nestrip.auth_mode {
                NestripAuthMode::OAuth => {
                    components::settings_row(
                        ui,
                        "Client ID",
                        Some("From your nest.rip OAuth application"),
                        |ui| {
                            let _ = components::text_field(
                                ui,
                                &mut self.draft.nestrip.client_id,
                                "Paste OAuth Client ID",
                                240.0,
                                true,
                            );
                        },
                    );
                    components::settings_divider(ui);

                    components::settings_row(
                        ui,
                        "Client secret",
                        Some(
                            "Stored locally in nestrip_credentials.json (optional for public apps)",
                        ),
                        |ui| {
                            let _ = components::password_field(
                                ui,
                                &mut self.nestrip_client_secret,
                                "Paste OAuth Client Secret",
                                240.0,
                                &mut self.reveal_client_secret,
                            );
                        },
                    );
                    components::settings_divider(ui);

                    let redirect_uri = self.draft.nestrip.redirect_uri();
                    components::settings_row(
                        ui,
                        "Redirect URI",
                        Some("Add this exact callback URL to your nest.rip OAuth app"),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = SPACE_2;
                            if components::icon_button(
                                ui,
                                Icon::Copy,
                                "Copy redirect URI",
                                false,
                                false,
                            )
                            .clicked()
                            {
                                match copy_text_to_clipboard(&redirect_uri) {
                                    Ok(()) => actions.push(SettingsAction::ToastSuccess(
                                        "Copied redirect URI to clipboard".to_string(),
                                    )),
                                    Err(err) => actions.push(SettingsAction::ToastError(format!(
                                        "Failed to copy redirect URI: {err}"
                                    ))),
                                }
                            }
                            render_mono_code_pill(ui, &redirect_uri);
                        },
                    );
                    components::settings_divider(ui);
                }
                NestripAuthMode::ApiKey => {
                    components::settings_row(
                        ui,
                        "API key",
                        Some("Stored locally in nestrip_credentials.json (needs uploads.write)"),
                        |ui| {
                            let _ = components::password_field(
                                ui,
                                &mut self.nestrip_api_key,
                                "Paste nest.rip API key",
                                260.0,
                                &mut self.reveal_api_key,
                            );
                        },
                    );
                    components::settings_divider(ui);
                }
            }

            // 5. Destination upload folder
            let mut folder_options: Vec<(Option<String>, String)> =
                Vec::with_capacity(nestrip_status.folders.len() + 2);
            folder_options.push((None, "Root (no folder)".to_string()));
            for folder in &nestrip_status.folders {
                let count_word = if folder.file_count == 1 {
                    "file"
                } else {
                    "files"
                };
                folder_options.push((
                    Some(folder.id.clone()),
                    format!("{} ({} {count_word})", folder.name, folder.file_count),
                ));
            }
            if let Some(ref saved_id) = self.draft.nestrip.folder_id {
                if !nestrip_status.folders.iter().any(|f| &f.id == saved_id) {
                    let fallback_name = self
                        .draft
                        .nestrip
                        .folder_name
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("Saved folder");
                    folder_options.push((Some(saved_id.clone()), fallback_name.to_string()));
                }
            }
            let selected_folder_label = match self.draft.nestrip.folder_id.as_deref() {
                None => "Root (no folder)".to_string(),
                Some(id) => nestrip_status
                    .folders
                    .iter()
                    .find(|f| f.id == id)
                    .map(|f| {
                        let count_word = if f.file_count == 1 { "file" } else { "files" };
                        format!("{} ({} {count_word})", f.name, f.file_count)
                    })
                    .unwrap_or_else(|| {
                        self.draft
                            .nestrip
                            .folder_name
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or("Saved folder")
                            .to_string()
                    }),
            };

            components::settings_row(
                ui,
                "Upload folder",
                Some("Optional nest.rip folder for uploaded clips"),
                |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    let can_refresh = nestrip_status.connected
                        && !nestrip_status.loading_folders
                        && !nestrip_status.verifying;
                    let refresh_resp = ui
                        .add_enabled_ui(can_refresh, |ui| {
                            components::icon_button(
                                ui,
                                Icon::Refresh,
                                "Refresh folders",
                                false,
                                false,
                            )
                        })
                        .inner
                        .on_disabled_hover_text("Connect nest.rip to load folders");
                    if can_refresh && refresh_resp.clicked() {
                        actions.push(SettingsAction::NestripRefreshAccount);
                    }

                    let drop_w = ui.available_width().clamp(160.0, 224.0);
                    if components::dropdown_select(
                        ui,
                        "settings_nestrip_folder",
                        &mut self.draft.nestrip.folder_id,
                        &selected_folder_label,
                        &folder_options,
                        drop_w,
                    ) {
                        self.draft.nestrip.folder_name =
                            self.draft.nestrip.folder_id.as_deref().and_then(|id| {
                                nestrip_status
                                    .folders
                                    .iter()
                                    .find(|f| f.id == id)
                                    .map(|f| f.name.clone())
                            });
                    }
                },
            );
            components::settings_divider(ui);

            // 6. Copy link after upload
            components::settings_row(
                ui,
                "Copy link after upload",
                Some("Copy the shareable nest.rip URL to your clipboard"),
                |ui| {
                    let _ =
                        components::toggle_switch(ui, &mut self.draft.nestrip.copy_url_on_upload);
                },
            );
            components::settings_divider(ui);

            // 7. Auto-upload saved clips
            components::settings_row(
                ui,
                "Auto-upload saved clips",
                Some("Upload newly saved clips automatically when connected"),
                |ui| {
                    let _ = components::toggle_switch(ui, &mut self.draft.nestrip.auto_upload);
                },
            );
        });
    }

    fn render_nestrip_account_row(
        &mut self,
        ui: &mut Ui,
        nestrip_status: &NestripUiStatus,
        actions: &mut Vec<SettingsAction>,
    ) {
        const ROW_PAD_Y: f32 = 10.0;
        ui.add_space(ROW_PAD_Y);

        let full_w = ui.available_width().max(240.0);
        let left_max_w = (full_w - 196.0).max(160.0);

        let (dot_color, dot_halo, title, subtitle) = if nestrip_status.connected {
            let title = match nestrip_status
                .username
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(user) => format!("Connected as @{user}"),
                None => "Connected (API key)".to_string(),
            };
            let subtitle = if nestrip_status.verifying || nestrip_status.loading_folders {
                "Refreshing account and folders…".to_string()
            } else if let Some(ref stats) = nestrip_status.stats {
                format_nestrip_quota_summary(stats)
            } else {
                "Ready to upload clips".to_string()
            };
            (STATUS_LIVE, true, title, subtitle)
        } else if nestrip_status.connecting {
            (
                ACCENT,
                true,
                "Waiting for browser sign-in…".to_string(),
                "Complete authorization in your browser to finish connecting.".to_string(),
            )
        } else {
            let title = if nestrip_status.verifying {
                "Verifying credentials…".to_string()
            } else {
                "Not connected".to_string()
            };
            (
                if nestrip_status.verifying {
                    ACCENT
                } else {
                    TEXT_MUTED
                },
                nestrip_status.verifying,
                title,
                "Sign in with nest.rip OAuth 2.0 or an API key to share clips.".to_string(),
            )
        };

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = SPACE_3;

            ui.allocate_ui_with_layout(
                Vec2::new(left_max_w, 0.0),
                Layout::left_to_right(Align::Min),
                |ui| {
                    ui.set_max_width(left_max_w);
                    ui.spacing_mut().item_spacing.x = SPACE_2;

                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::new(14.0, 18.0), Sense::hover());
                    components::status_dot(ui.painter(), dot_rect.center(), dot_color, dot_halo);

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(
                            RichText::new(&title)
                                .font(font_medium(13.0))
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            RichText::new(&subtitle)
                                .font(font_regular(12.0))
                                .color(TEXT_SECONDARY),
                        );
                    });
                },
            );

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;
                let busy = nestrip_status.verifying || nestrip_status.loading_folders;

                if nestrip_status.connected {
                    if components::secondary_button(ui, Some(Icon::LogOut), "Disconnect")
                        .on_hover_text("Clear local nest.rip session credentials")
                        .clicked()
                    {
                        actions.push(SettingsAction::NestripDisconnect);
                    }
                    let refresh_resp = ui
                        .add_enabled_ui(!busy, |ui| {
                            components::icon_button(
                                ui,
                                Icon::Refresh,
                                "Refresh account and folders",
                                false,
                                false,
                            )
                        })
                        .inner;
                    if !busy && refresh_resp.clicked() {
                        actions.push(SettingsAction::NestripRefreshAccount);
                    }
                } else if nestrip_status.connecting {
                    if components::secondary_button(ui, Some(Icon::Close), "Cancel")
                        .on_hover_text("Cancel browser sign-in and close local callback server")
                        .clicked()
                    {
                        actions.push(SettingsAction::NestripCancelOAuth);
                    }
                } else {
                    match self.draft.nestrip.auth_mode {
                        NestripAuthMode::OAuth => {
                            let has_client_id = !self.draft.nestrip.client_id.trim().is_empty();
                            let can_connect = has_client_id && !busy;
                            let resp = ui
                                .add_enabled_ui(can_connect, |ui| {
                                    components::primary_button(
                                        ui,
                                        Some(Icon::Upload),
                                        "Connect nest.rip",
                                    )
                                })
                                .inner
                                .on_hover_text(
                                    "Authorize cliprs in your browser with nest.rip OAuth 2.0",
                                )
                                .on_disabled_hover_text("Enter your Client ID below first");
                            if can_connect && resp.clicked() {
                                actions.push(SettingsAction::NestripConnectOAuth {
                                    config: self.draft.nestrip.clone(),
                                    client_secret: self.nestrip_client_secret.clone(),
                                });
                            }
                        }
                        NestripAuthMode::ApiKey => {
                            let has_api_key = !self.nestrip_api_key.trim().is_empty();
                            let can_verify = has_api_key && !busy;
                            let label = if nestrip_status.verifying {
                                "Verifying…"
                            } else {
                                "Verify API key"
                            };
                            let resp = ui
                                .add_enabled_ui(can_verify, |ui| {
                                    components::primary_button(ui, Some(Icon::Check), label)
                                })
                                .inner
                                .on_hover_text("Verify your nest.rip API key and fetch folders")
                                .on_disabled_hover_text("Enter your API key below first");
                            if can_verify && resp.clicked() {
                                actions.push(SettingsAction::NestripVerifyApiKey {
                                    config: self.draft.nestrip.clone(),
                                    api_key: self.nestrip_api_key.clone(),
                                });
                            }
                        }
                    }
                }
            });
        });

        ui.add_space(ROW_PAD_Y);
    }

    fn render_about_diagnostics_group(&self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        let log_path = crate::logging::log_file_path();
        let log_path_str = log_path.display().to_string();

        components::settings_group(ui, "About & Diagnostics", None, |ui| {
            // 1. cliprs version & license
            components::settings_row(
                ui,
                "cliprs version",
                Some("MIT / Apache-2.0 · Zero telemetry"),
                |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    render_mono_code_pill(ui, concat!("v", env!("CARGO_PKG_VERSION")));
                    components::icon_widget(ui, Icon::Info, 15.0, TEXT_MUTED)
                        .on_hover_text("Native Rust game clipper — all media stays local");
                },
            );
            components::settings_divider(ui);

            // 2. Persistent logs & crash reports folder
            const ROW_PAD_Y: f32 = 10.0;
            ui.add_space(ROW_PAD_Y);

            let full_w = ui.available_width().max(200.0);
            let max_left_w = ((full_w - SPACE_4) * 0.62).max(140.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = SPACE_3;
                ui.allocate_ui_with_layout(
                    Vec2::new(max_left_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_max_width(max_left_w);
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(
                            RichText::new("Logs & crash reports")
                                .font(font_medium(13.0))
                                .color(TEXT_PRIMARY),
                        );
                        render_truncated_mono_path(ui, &log_path_str, max_left_w);
                    },
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if components::secondary_button(ui, Some(Icon::Folder), "Open logs folder")
                        .on_hover_text(crate::logging::logs_dir().display().to_string())
                        .clicked()
                    {
                        let dir = crate::logging::logs_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        if let Err(err) = open_folder_selecting(&dir) {
                            actions.push(SettingsAction::ToastError(format!(
                                "Failed to open logs folder: {err}"
                            )));
                        }
                    }
                });
            });

            ui.add_space(ROW_PAD_Y);
        });
    }
}

// ============================================================================
// Grouped Inset Layout & Sub-Row Helpers
// ============================================================================

/// Renders a macOS inset settings group identical in surface/padding to [`components::settings_group`],
/// with a right-aligned custom action widget (such as a ghost button) in the group header.
fn settings_group_with_action(
    ui: &mut Ui,
    title: &str,
    add_header_action: impl FnOnce(&mut Ui),
    add_rows: impl FnOnce(&mut Ui),
) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;

        ui.horizontal(|ui| {
            ui.add_space(SPACE_1);
            ui.label(
                RichText::new(title)
                    .font(font_semibold(17.0))
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                add_header_action(ui);
            });
        });

        ui.add_space(SPACE_2);

        Frame::NONE
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CORNER_CARD)
            .inner_margin(Margin::symmetric(SPACE_4 as i8, SPACE_1 as i8))
            .shadow(Shadow::NONE)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                add_rows(ui);
            });
    });
}

fn render_audio_track_header(
    ui: &mut Ui,
    live_icon: Icon,
    muted_icon: Icon,
    title: &str,
    description: &str,
    track: &mut AudioTrackSettings,
) {
    ui.add_space(SPACE_3);

    ui.horizontal(|ui| {
        ui.set_min_height(36.0);
        ui.spacing_mut().item_spacing.x = SPACE_2;

        let icon = if track.muted { muted_icon } else { live_icon };
        let icon_color = if !track.enabled {
            TEXT_MUTED
        } else if track.muted {
            DESTRUCTIVE
        } else {
            TEXT_SECONDARY
        };
        components::icon_widget(ui, icon, 16.0, icon_color);

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(
                RichText::new(title)
                    .font(font_medium(13.0))
                    .color(if track.enabled {
                        TEXT_PRIMARY
                    } else {
                        TEXT_SECONDARY
                    }),
            );
            ui.label(
                RichText::new(description)
                    .font(font_regular(12.0))
                    .color(if track.enabled {
                        TEXT_SECONDARY
                    } else {
                        TEXT_MUTED
                    }),
            );
        });

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = SPACE_2;
            let _ = components::toggle_switch(ui, &mut track.enabled);

            let mute_tooltip = if track.muted {
                "Unmute track"
            } else {
                "Mute track"
            };
            let mute_resp = ui
                .add_enabled_ui(track.enabled, |ui| {
                    components::icon_button(ui, icon, mute_tooltip, track.muted, false)
                })
                .inner;
            if track.enabled && mute_resp.clicked() {
                track.muted = !track.muted;
            }
        });
    });

    ui.add_space(SPACE_2);
}

fn render_audio_track_details(ui: &mut Ui, enabled: bool, add_contents: impl FnOnce(&mut Ui)) {
    ui.add_enabled_ui(enabled, |ui| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(AUDIO_SUBROW_INDENT);

            let inner_w = ui.available_width().max(160.0);
            ui.allocate_ui_with_layout(
                Vec2::new(inner_w, 0.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = SPACE_2;
                    add_contents(ui);
                },
            );
        });
    });
    ui.add_space(SPACE_3);
}

fn render_subrow_layout(
    ui: &mut Ui,
    label: &str,
    description: Option<&str>,
    enabled: bool,
    add_control: impl FnOnce(&mut Ui),
) {
    let label_color = if enabled { TEXT_SECONDARY } else { TEXT_MUTED };
    let desc_color = TEXT_MUTED;

    ui.horizontal(|ui| {
        ui.set_min_height(32.0);
        ui.spacing_mut().item_spacing.x = SPACE_3;
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(
                RichText::new(label)
                    .font(font_medium(12.5))
                    .color(label_color),
            );
            if let Some(desc) = description {
                ui.label(
                    RichText::new(desc)
                        .font(font_regular(11.5))
                        .color(desc_color),
                );
            }
        });

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            add_control(ui);
        });
    });
}

fn render_device_subrow(
    ui: &mut Ui,
    id_salt: &str,
    label: &str,
    selected_id: &mut Option<String>,
    devices: &[AudioDeviceInfo],
    enabled: bool,
) {
    let mut options: Vec<(Option<String>, String)> = Vec::with_capacity(devices.len() + 1);
    options.push((None, "System default".to_string()));
    for dev in devices {
        let display = if dev.is_default {
            format!("{} (Default)", dev.name)
        } else {
            dev.name.clone()
        };
        options.push((Some(dev.id.clone()), display));
    }

    let selected_label = match selected_id.as_deref() {
        None => "System default".to_string(),
        Some(id) => devices
            .iter()
            .find(|d| d.id == id)
            .map(|d| {
                if d.is_default {
                    format!("{} (Default)", d.name)
                } else {
                    d.name.clone()
                }
            })
            .unwrap_or_else(|| format!("Saved device ({id})")),
    };

    render_subrow_layout(ui, label, None, enabled, |ui| {
        let drop_w = ui.available_width().clamp(180.0, 290.0);
        let _ = components::dropdown_select(
            ui,
            id_salt,
            selected_id,
            &selected_label,
            &options,
            drop_w,
        );
    });
}

fn render_gain_subrow(ui: &mut Ui, id_salt: &str, gain_db: &mut f32, enabled: bool) {
    render_subrow_layout(ui, "Gain", None, enabled, |ui| {
        ui.spacing_mut().item_spacing.x = SPACE_2;
        let clean_db = if gain_db.abs() < 0.05 { 0.0 } else { *gain_db };
        let readout_color = if enabled { TEXT_PRIMARY } else { TEXT_MUTED };
        render_mono_readout(ui, &format!("{clean_db:+.1} dB"), readout_color);

        let mut val = (*gain_db).clamp(-24.0, 12.0);
        if components::sleek_slider(ui, id_salt, &mut val, -24.0..=12.0, SLIDER_WIDTH).changed() {
            let snapped = (val * 2.0).round() * 0.5;
            *gain_db = if snapped.abs() < 0.05 {
                0.0
            } else {
                snapped.clamp(-24.0, 12.0)
            };
        }
    });
}

fn render_toggle_subrow(
    ui: &mut Ui,
    label: &str,
    description: &str,
    value: &mut bool,
    enabled: bool,
) {
    render_subrow_layout(ui, label, Some(description), enabled, |ui| {
        let _ = components::toggle_switch(ui, value);
    });
}

fn render_hotkey_settings_row(
    ui: &mut Ui,
    id_salt: &str,
    title: &str,
    description: &str,
    value: &mut String,
    required: bool,
    is_duplicate: bool,
) -> bool {
    let mut changed = false;
    let mut status = validate_hotkey_field(value, required);
    if status == HotkeyValidation::Valid && is_duplicate {
        status = HotkeyValidation::Invalid("Duplicate shortcut".to_string());
    }

    components::settings_row(ui, title, Some(description), |ui| {
        ui.spacing_mut().item_spacing.x = SPACE_2;

        // Trailing fixed-width status slot keeps all 4 hotkey controls vertically aligned.
        let (slot_rect, slot_resp) =
            ui.allocate_exact_size(Vec2::new(HOTKEY_STATUS_SLOT_WIDTH, 24.0), Sense::hover());
        match &status {
            HotkeyValidation::Valid => {
                if ui.is_rect_visible(slot_rect) {
                    let icon_rect = Rect::from_center_size(slot_rect.center(), Vec2::splat(15.0));
                    components::paint_icon(ui.painter(), icon_rect, Icon::Check, STATUS_LIVE, 1.85);
                }
                let _ = slot_resp.on_hover_text("Valid hotkey");
            }
            HotkeyValidation::Unbound => {
                if ui.is_rect_visible(slot_rect) {
                    let painter = ui.painter();
                    let galley =
                        painter.layout_no_wrap("Off".to_owned(), font_mono(10.5), TEXT_MUTED);
                    let pill_size = Vec2::new(32.0, 20.0);
                    let pill_rect = Rect::from_center_size(slot_rect.center(), pill_size);
                    painter.rect(
                        pill_rect,
                        CORNER_SM,
                        BG_CONTROL,
                        Stroke::new(1.0, BORDER_SUBTLE),
                        StrokeKind::Inside,
                    );
                    painter.galley(pill_rect.center() - galley.size() * 0.5, galley, TEXT_MUTED);
                }
                let _ = slot_resp.on_hover_text("Optional binding disabled");
            }
            HotkeyValidation::Invalid(msg) => {
                if ui.is_rect_visible(slot_rect) {
                    let icon_rect = Rect::from_center_size(slot_rect.center(), Vec2::splat(15.0));
                    components::paint_icon(
                        ui.painter(),
                        icon_rect,
                        Icon::AlertCircle,
                        DESTRUCTIVE,
                        1.75,
                    );
                }
                let _ = slot_resp.on_hover_text(msg);
            }
        }

        // Fixed-width clear slot beside optional bindings so all 4 keycap buttons stay aligned.
        let can_clear = !required && !value.trim().is_empty();
        if can_clear {
            let (clear_rect, clear_resp) =
                ui.allocate_exact_size(Vec2::splat(HOTKEY_CLEAR_SLOT_WIDTH), Sense::click());
            if clear_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if ui.is_rect_visible(clear_rect) {
                let hover_t = ui
                    .ctx()
                    .animate_bool_responsive(clear_resp.id.with("h"), clear_resp.hovered());
                if hover_t > 0.01 {
                    ui.painter().rect_filled(
                        clear_rect,
                        CORNER_SM,
                        BG_CONTROL.lerp_to_gamma(DESTRUCTIVE_SOFT, hover_t),
                    );
                }
                components::paint_icon(
                    ui.painter(),
                    Rect::from_center_size(clear_rect.center(), Vec2::splat(13.0)),
                    Icon::Close,
                    TEXT_MUTED.lerp_to_gamma(DESTRUCTIVE, hover_t),
                    1.6,
                );
            }
            if clear_resp.on_hover_text("Clear shortcut").clicked() {
                value.clear();
                changed = true;
            }
        } else {
            let _ = ui.allocate_exact_size(Vec2::splat(HOTKEY_CLEAR_SLOT_WIDTH), Sense::hover());
        }

        // Fixed 148px click-to-record tactile keycap button
        if components::hotkey_recorder(ui, id_salt, value, required, HOTKEY_FIELD_WIDTH).changed() {
            changed = true;
        }

        // Concise DESTRUCTIVE inline error message beside the control when invalid
        if let HotkeyValidation::Invalid(ref msg) = status {
            let max_msg_w = ui.available_width().max(0.0);
            if max_msg_w >= 48.0 {
                let font = font_regular(11.5);
                let display = fit_text_head(ui.painter(), msg, &font, max_msg_w);
                ui.add(
                    egui::Label::new(RichText::new(display).font(font).color(DESTRUCTIVE))
                        .selectable(false),
                )
                .on_hover_text(msg);
            }
        }
    });

    changed
}

/// Small muted info icon with a multi-line hover tooltip for contextual setting help.
fn help_hint(ui: &mut Ui, tooltip: &str) -> egui::Response {
    components::icon_widget(ui, Icon::Info, 14.0, TEXT_MUTED).on_hover_text(tooltip)
}

/// Replay duration input: precision slider + editable numeric field (`5..=300` seconds).
///
/// Rendered into a right-aligned [`settings_row`] control column; the slider handles coarse
/// adjustment while the field accepts any exact value in the valid range.
fn duration_input_control(ui: &mut Ui, id_salt: &str, secs: &mut u32) {
    ui.spacing_mut().item_spacing.x = SPACE_2;
    ui.label(
        RichText::new("s")
            .font(font_regular(12.0))
            .color(TEXT_MUTED),
    );
    components::number_field(ui, (id_salt, "field"), secs, 5..=300, 56.0);
    let mut slider_val = (*secs as f32).clamp(5.0, 300.0);
    if components::sleek_slider(
        ui,
        (id_salt, "slider"),
        &mut slider_val,
        5.0..=300.0,
        SLIDER_WIDTH,
    )
    .changed()
    {
        *secs = (slider_val.round() as u32).clamp(5, 300);
    }
}

/// Frame rate input: precision slider + editable numeric field (`1..=240` fps).
fn fps_input_control(ui: &mut Ui, id_salt: &str, fps: &mut u32) {
    ui.spacing_mut().item_spacing.x = SPACE_2;
    ui.label(
        RichText::new("fps")
            .font(font_regular(12.0))
            .color(TEXT_MUTED),
    );
    components::number_field(ui, (id_salt, "field"), fps, 1..=240, 56.0);
    let mut slider_val = (*fps as f32).clamp(1.0, 240.0);
    if components::sleek_slider(
        ui,
        (id_salt, "slider"),
        &mut slider_val,
        1.0..=240.0,
        SLIDER_WIDTH,
    )
    .changed()
    {
        *fps = (slider_val.round() as u32).clamp(1, 240);
    }
}

/// Resolution input: preset dropdown (Source / 1080p / 720p / Custom) plus editable
/// width × height fields whenever `Custom` is selected.
///
/// The Custom dropdown entry always carries the current custom dimensions so the popup
/// checkmark stays in sync while the fields are edited.
fn resolution_input_control(ui: &mut Ui, id_salt: &str, resolution: &mut ResolutionPreset) {
    ui.spacing_mut().item_spacing.x = SPACE_2;
    let (custom_w, custom_h) = match *resolution {
        ResolutionPreset::Custom { width, height } => (width, height),
        _ => (1920, 1080),
    };
    let options = [
        (ResolutionPreset::Source, "Source".to_string()),
        (ResolutionPreset::P1080, "1080p".to_string()),
        (ResolutionPreset::P720, "720p".to_string()),
        (
            ResolutionPreset::Custom {
                width: custom_w,
                height: custom_h,
            },
            "Custom".to_string(),
        ),
    ];
    let selected_label = match *resolution {
        ResolutionPreset::Source => "Source",
        ResolutionPreset::P1080 => "1080p",
        ResolutionPreset::P720 => "720p",
        ResolutionPreset::Custom { .. } => "Custom",
    };
    let _ = components::dropdown_select(
        ui,
        (id_salt, "dropdown"),
        resolution,
        selected_label,
        &options,
        118.0,
    );

    if let ResolutionPreset::Custom { width, height } = *resolution {
        let mut w = width;
        let mut h = height;
        // Right-to-left column: dropdown sits rightmost; fields extend to its left as W × H.
        components::number_field(ui, (id_salt, "height"), &mut h, 64..=4320, 52.0);
        ui.label(
            RichText::new("×")
                .font(font_regular(12.0))
                .color(TEXT_MUTED),
        );
        components::number_field(ui, (id_salt, "width"), &mut w, 64..=7680, 52.0);
        *resolution = ResolutionPreset::Custom {
            width: w,
            height: h,
        };
    }
}

fn format_mb_compact(mb: f64) -> String {
    if mb >= 1000.0 {
        format!("{:.2} GB", mb / 1000.0)
    } else if mb >= 100.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{mb:.1} MB")
    }
}

/// Human-readable resolution preset label used by the auto-compress summary.
fn resolution_preset_label(resolution: ResolutionPreset) -> String {
    match resolution {
        ResolutionPreset::Source => "source".to_string(),
        ResolutionPreset::P1080 => "1080p".to_string(),
        ResolutionPreset::P720 => "720p".to_string(),
        ResolutionPreset::Custom { width, height } => format!("{width}×{height}"),
    }
}

/// Short audio codec label used by the auto-compress summary.
fn audio_codec_label(codec: AudioCodec) -> &'static str {
    match codec {
        AudioCodec::Aac => "AAC",
        AudioCodec::Opus => "Opus",
        AudioCodec::Pcm => "PCM",
    }
}

/// One-line summary of the effective auto-compress configuration (target or advanced overrides).
///
/// `cfg` is expected to have `auto_compress = true` when previewing disabled settings, so the
/// row can explain what would happen before the toggle is enabled.
fn auto_compress_summary(cfg: &AppConfig) -> String {
    let options = &cfg.auto_compress_options;
    match options.mode {
        AutoCompressMode::Basic => {
            let target = options.target_mb();
            let estimated = cfg.estimated_clip_mb();
            let container = cfg
                .effective_video_codec()
                .container_ext()
                .to_ascii_uppercase();
            if cfg.auto_compress_target_reachable() {
                format!(
                    "Fit within {} — est. {} per {}s clip at {} kbps video + {} kbps audio → {container}",
                    format_mb_compact(target),
                    format_mb_compact(estimated),
                    cfg.buffer.duration_secs,
                    cfg.video_bitrate_kbps(),
                    cfg.active_audio_bitrate_kbps(),
                )
            } else {
                format!(
                    "Target {} is not reachable — clips will be ~{} ({AUTO_COMPRESS_MIN_VIDEO_KBPS} kbps video floor)",
                    format_mb_compact(target),
                    format_mb_compact(estimated),
                )
            }
        }
        AutoCompressMode::Advanced => format!(
            "{} · {} kbps · {} · {} fps · {}s GOP · {} {} kbps → .{}",
            options.codec.display_label(),
            options.bitrate_kbps,
            resolution_preset_label(options.resolution),
            options.fps,
            options.keyframe_interval_secs,
            audio_codec_label(cfg.effective_audio_codec()),
            cfg.effective_audio_bitrate_kbps(),
            cfg.effective_video_codec().container_ext(),
        ),
    }
}

/// Explicit warning explaining why a Basic-mode target cannot be reached and what to expect.
fn auto_compress_target_warning(cfg: &AppConfig) -> String {
    let target = cfg.auto_compress_options.target_mb();
    let estimated = cfg.estimated_clip_mb();
    format!(
        "{}s clips cannot reach {}: {AUTO_COMPRESS_MIN_VIDEO_KBPS} kbps minimum video + {} kbps audio ≈ {} per clip. Clips will be ~{} at {} kbps video. Lower the target, shorten the replay window, or disable audio tracks.",
        cfg.buffer.duration_secs,
        format_mb_compact(target),
        cfg.active_audio_bitrate_kbps(),
        format_mb_compact(cfg.basic_auto_compress_floor_mb()),
        format_mb_compact(estimated),
        cfg.video_bitrate_kbps(),
    )
}

fn render_storage_estimate_strip(ui: &mut Ui, cfg: &AppConfig, est: &StorageEstimate) {
    let duration_label = format!("Est. clip ({}s)", cfg.buffer.duration_secs);
    let clip_val = format!("~{}", format_mb_compact(est.clip_mb));
    let min_val = format!("~{}/min", format_mb_compact(est.mb_per_minute));
    let ten_val = format!("~{}", format_mb_compact(est.ten_clips_mb));
    let ram_val = format!("~{:.0} / {} MB", est.ram_mib, cfg.buffer.max_memory_mb);
    let ram_color = if est.exceeds_ram_cap {
        STATUS_WARNING
    } else {
        TEXT_PRIMARY
    };

    ui.add_space(SPACE_1);
    Frame::NONE
        .fill(BG_INPUT)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CORNER_SM)
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(SPACE_4, SPACE_1);
                render_estimate_metric(ui, &duration_label, &clip_val, TEXT_PRIMARY);
                render_estimate_metric(ui, "Per minute", &min_val, TEXT_SECONDARY);
                render_estimate_metric(ui, "10 clips", &ten_val, TEXT_SECONDARY);
                render_estimate_metric(ui, "Buffer RAM", &ram_val, ram_color);
                if cfg.auto_compress {
                    let label = match cfg.auto_compress_options.mode {
                        AutoCompressMode::Basic => {
                            let status = if cfg.auto_compress_target_reachable() {
                                "target"
                            } else {
                                "over target"
                            };
                            format!(
                                "auto-compress · {} {status}",
                                format_mb_compact(cfg.auto_compress_options.target_size_mb)
                            )
                        }
                        AutoCompressMode::Advanced => format!(
                            "auto-compress · {} · {} kbps",
                            cfg.effective_video_codec().display_label(),
                            cfg.video_bitrate_kbps()
                        ),
                    };
                    render_mono_code_pill(ui, &label);
                }
            });
        });
    ui.add_space(SPACE_2);
}

fn render_estimate_metric(ui: &mut Ui, label: &str, value: &str, value_color: Color32) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.label(
            RichText::new(label)
                .font(font_regular(10.5))
                .color(TEXT_MUTED),
        );
        ui.label(
            RichText::new(value)
                .font(font_mono(11.5))
                .color(value_color),
        );
    });
}

fn render_mono_readout(ui: &mut Ui, text: &str, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(VALUE_READOUT_WIDTH, 20.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let galley = painter.layout_no_wrap(text.to_owned(), font_mono(12.0), color);
        let pos = Pos2::new(
            rect.right() - galley.size().x,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, galley, color);
    }
}

fn render_validation_error_pill(ui: &mut Ui, err: &str, max_width: f32) {
    let font = font_medium(11.5);
    // Horizontal chrome: 10px left pad + 13px icon + 6px gap + 10px right pad = 39px
    let text_budget = (max_width - 39.0).max(24.0);
    let display = fit_text_head(ui.painter(), err, &font, text_budget);
    let text_galley = ui.painter().layout_no_wrap(display, font, DESTRUCTIVE);
    let pill_w = (39.0 + text_galley.size().x).min(max_width);

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(pill_w, 26.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_PILL,
            DESTRUCTIVE_SOFT,
            Stroke::new(1.0, DESTRUCTIVE_BORDER),
            StrokeKind::Inside,
        );
        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 10.0 + 6.5, rect.center().y),
            Vec2::splat(13.0),
        );
        components::paint_icon(painter, icon_rect, Icon::AlertCircle, DESTRUCTIVE, 1.65);

        let text_pos = Pos2::new(
            rect.left() + 29.0,
            rect.center().y - text_galley.size().y * 0.5,
        );
        painter.galley(text_pos, text_galley, DESTRUCTIVE);
    }
    let _ = resp.on_hover_text(err);
}

fn render_inline_warning_banner(ui: &mut Ui, message: &str) {
    Frame::NONE
        .fill(STATUS_WARNING_SOFT)
        .stroke(Stroke::new(1.0, STATUS_WARNING_BORDER))
        .corner_radius(CORNER_CONTROL)
        .inner_margin(Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8))
        .shadow(Shadow::NONE)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;
                components::icon_widget(ui, Icon::AlertCircle, 14.0, STATUS_WARNING);
                ui.label(
                    RichText::new(message)
                        .font(font_regular(12.0))
                        .color(STATUS_WARNING),
                );
            });
        });
}

fn render_inline_error_banner(ui: &mut Ui, message: &str) {
    Frame::NONE
        .fill(DESTRUCTIVE_SOFT)
        .stroke(Stroke::new(1.0, DESTRUCTIVE_BORDER))
        .corner_radius(CORNER_CONTROL)
        .inner_margin(Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8))
        .shadow(Shadow::NONE)
        .show(ui, |ui| {
            let inner_w = ui.available_width().max(120.0);
            ui.set_width(inner_w);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;
                components::icon_widget(ui, Icon::AlertCircle, 14.0, DESTRUCTIVE);
                ui.allocate_ui_with_layout(
                    Vec2::new((inner_w - 24.0).max(80.0), 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(message)
                                    .font(font_regular(12.0))
                                    .color(TEXT_PRIMARY),
                            )
                            .wrap(),
                        );
                    },
                );
            });
        });
}

fn render_mono_code_pill(ui: &mut Ui, text: &str) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font_mono(11.5), TEXT_SECONDARY);
    let desired = Vec2::new(galley.size().x + 20.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_CONTROL,
            BG_INPUT,
            Stroke::new(1.0, BORDER_SUBTLE),
            StrokeKind::Inside,
        );
        painter.galley(
            Pos2::new(rect.left() + 10.0, rect.center().y - galley.size().y * 0.5),
            galley,
            TEXT_SECONDARY,
        );
    }
    let _ = resp.on_hover_text(text);
}

fn format_nestrip_quota_summary(stats: &NestripFileStats) -> String {
    let file_word = if stats.total_files == 1 {
        "file"
    } else {
        "files"
    };
    if stats.max_quota > 0 {
        format!(
            "{} / {} used · {} {file_word}",
            format_bytes(stats.used_quota),
            format_bytes(stats.max_quota),
            stats.total_files
        )
    } else {
        format!(
            "{} used · {} {file_word}",
            format_bytes(stats.total_size),
            stats.total_files
        )
    }
}

fn render_truncated_mono_path(ui: &mut Ui, full_path: &str, max_width: f32) {
    if max_width < 48.0 || full_path.is_empty() {
        return;
    }
    let font = font_mono(11.5);
    let display = fit_mono_tail(ui.painter(), full_path, &font, max_width);
    ui.add(egui::Label::new(RichText::new(display).font(font).color(TEXT_MUTED)).selectable(false))
        .on_hover_text(full_path);
}

fn fit_mono_tail(painter: &Painter, text: &str, font: &FontId, max_width: f32) -> String {
    let full_w = painter
        .layout_no_wrap(text.to_owned(), font.clone(), TEXT_MUTED)
        .size()
        .x;
    if full_w <= max_width {
        return text.to_owned();
    }
    let char_w = painter
        .layout_no_wrap("0".to_owned(), font.clone(), TEXT_MUTED)
        .size()
        .x
        .max(6.0);
    let max_chars = ((max_width / char_w).floor() as usize).max(4);
    truncate_tail_chars(text, max_chars)
}

fn fit_text_head(painter: &Painter, text: &str, font: &FontId, max_width: f32) -> String {
    if max_width <= 0.0 || text.is_empty() {
        return String::new();
    }
    let full_w = painter
        .layout_no_wrap(text.to_owned(), font.clone(), TEXT_PRIMARY)
        .size()
        .x;
    if full_w <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let candidate: String = chars[..mid]
            .iter()
            .copied()
            .chain(std::iter::once('…'))
            .collect();
        let w = painter
            .layout_no_wrap(candidate, font.clone(), TEXT_PRIMARY)
            .size()
            .x;
        if w <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo]
        .iter()
        .copied()
        .chain(std::iter::once('…'))
        .collect()
}

fn truncate_tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars || max_chars == 0 {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let skip = total.saturating_sub(max_chars - 1);
    let tail: String = text.chars().skip(skip).collect();
    format!("…{tail}")
}

fn detect_duplicate_hotkeys(specs: &[&str; 4]) -> [bool; 4] {
    let mut seen = HashSet::new();
    let mut duplicates = [false; 4];
    for (idx, spec) in specs.iter().enumerate() {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(parsed) = parse_hotkey(trimmed) {
            if !seen.insert(parsed.id()) {
                duplicates[idx] = true;
            }
        }
    }
    duplicates
}

fn encoder_preference_label(pref: EncoderPreference, detected: &[EncoderDescriptor]) -> String {
    let hw_tag = |enc: &EncoderDescriptor| if enc.is_hardware { "[HW]" } else { "[SW]" };

    match pref {
        EncoderPreference::Auto => {
            if let Some(best) = detected.first() {
                format!("Auto · {} {}", hw_tag(best), best.name)
            } else {
                "Auto (Best GPU)".to_string()
            }
        }
        EncoderPreference::Nvenc => {
            if let Some(enc) = detected
                .iter()
                .find(|e| e.preference == EncoderPreference::Nvenc)
            {
                format!("{} {}", hw_tag(enc), enc.name)
            } else {
                "[HW] NVIDIA NVENC".to_string()
            }
        }
        EncoderPreference::Amf => {
            if let Some(enc) = detected
                .iter()
                .find(|e| e.preference == EncoderPreference::Amf)
            {
                format!("{} {}", hw_tag(enc), enc.name)
            } else {
                "[HW] AMD AMF".to_string()
            }
        }
        EncoderPreference::QuickSync => {
            if let Some(enc) = detected
                .iter()
                .find(|e| e.preference == EncoderPreference::QuickSync)
            {
                format!("{} {}", hw_tag(enc), enc.name)
            } else {
                "[HW] Intel QuickSync".to_string()
            }
        }
        EncoderPreference::Software => {
            if let Some(enc) = detected.iter().find(|e| !e.is_hardware) {
                format!("[SW] {}", enc.name)
            } else {
                "[SW] Software (CPU fallback)".to_string()
            }
        }
    }
}

// ============================================================================
// Pure Settings Validation & Diffing Helpers (Unit-Tested)
// ============================================================================

/// Validate an individual hotkey string using `crate::hotkey::parse_hotkey`.
pub fn validate_hotkey_field(spec: &str, required: bool) -> HotkeyValidation {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        if required {
            return HotkeyValidation::Invalid("Save Clip hotkey cannot be empty".to_string());
        }
        return HotkeyValidation::Unbound;
    }
    match parse_hotkey(trimmed) {
        Ok(_) => HotkeyValidation::Valid,
        Err(err) => HotkeyValidation::Invalid(err.to_string()),
    }
}

/// Validate all 4 hotkey bindings (required `save_clip`, syntax via `parse_hotkey`, and uniqueness).
pub fn validate_hotkeys_only(hotkeys: &HotkeyConfig) -> std::result::Result<(), String> {
    let mut seen_ids = HashSet::new();
    let bindings = [
        ("Save Clip", hotkeys.save_clip.as_str(), true),
        ("Toggle Recording", hotkeys.toggle_recording.as_str(), false),
        ("Toggle Mic Mute", hotkeys.toggle_mic_mute.as_str(), false),
        ("Open Library", hotkeys.open_library.as_str(), false),
    ];

    for (name, spec, required) in bindings {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            if required {
                return Err(format!("{name} hotkey cannot be empty"));
            }
            continue;
        }
        let parsed = parse_hotkey(trimmed).map_err(|e| format!("{name}: {e}"))?;
        if !seen_ids.insert(parsed.id()) {
            return Err(format!(
                "Duplicate hotkey '{trimmed}' assigned to {name}; shortcuts must be unique"
            ));
        }
    }

    Ok(())
}

/// Validate the full settings draft including core `AppConfig::validate()` and all hotkey bindings
/// plus duplicate hotkey conflict detection.
pub fn validate_settings_draft(config: &AppConfig) -> std::result::Result<(), String> {
    config.validate().map_err(|e| e.to_string())?;
    validate_hotkeys_only(&config.hotkeys)?;
    Ok(())
}

/// Returns `true` when transitioning from `old` to `new` requires restarting [`crate::RecordingPipeline`].
///
/// Changes strictly to hotkeys, chime, clipboard-on-save, start-minimized, or autostart do not
/// require interrupting the live replay buffer. Changes to `capture`, `encoder`, `buffer`, `audio`,
/// or `output_dir` restart the pipeline so the new settings take effect immediately.
pub fn needs_pipeline_restart(old: &AppConfig, new: &AppConfig) -> bool {
    old.auto_compress != new.auto_compress
        || old.auto_compress_options != new.auto_compress_options
        || old.clip_everything != new.clip_everything
        || old.capture != new.capture
        || old.encoder != new.encoder
        || old.buffer != new.buffer
        || old.audio != new.audio
        || old.output_dir != new.output_dir
}

/// Parse a comma-separated list of executable names (e.g. `"Discord.exe, ts3client_win64.exe"`).
pub fn parse_process_name_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Join executable names into a compact comma-separated string for text inputs.
pub fn format_process_name_list(names: &[String]) -> String {
    names.join(", ")
}

#[cfg(test)]
mod tests {
    use cliprs_encoder::EncoderVendor;

    use super::*;
    use crate::ui::theme::{apply_cliprs_theme, BG_CANVAS};

    #[test]
    fn validates_hotkeys_and_rejects_duplicates_or_invalid_specs() {
        let mut cfg = AppConfig::default();
        cfg.hotkeys.save_clip = "F8".to_string();
        assert!(validate_settings_draft(&cfg).is_ok());

        // Empty save_clip rejected
        cfg.hotkeys.save_clip = "   ".to_string();
        assert!(validate_settings_draft(&cfg).is_err());

        // Invalid key token rejected
        cfg.hotkeys.save_clip = "Ctrl+NotAKey".to_string();
        assert!(validate_settings_draft(&cfg).is_err());

        // Duplicate binding rejected
        cfg.hotkeys.save_clip = "F8".to_string();
        cfg.hotkeys.toggle_recording = "f8".to_string();
        let dup_err = validate_settings_draft(&cfg).unwrap_err();
        assert!(dup_err.contains("Duplicate hotkey"));

        // Optional bindings may be left empty
        cfg.hotkeys.toggle_recording.clear();
        cfg.hotkeys.toggle_mic_mute.clear();
        cfg.hotkeys.open_library.clear();
        assert!(validate_settings_draft(&cfg).is_ok());
    }

    #[test]
    fn validates_auto_compress_target_and_advanced_overrides() {
        let mut cfg = AppConfig::default();
        cfg.auto_compress = true;

        cfg.auto_compress_options.target_size_mb = 0.5;
        let err = validate_settings_draft(&cfg).expect_err("target below 1 MB");
        assert!(err.contains("target_size_mb"), "unexpected error: {err}");

        cfg.auto_compress_options.target_size_mb = 10_241.0;
        let err = validate_settings_draft(&cfg).expect_err("target above cap");
        assert!(err.contains("target_size_mb"), "unexpected error: {err}");

        cfg.auto_compress_options.target_size_mb = 25.0;
        cfg.auto_compress_options.mode = AutoCompressMode::Advanced;
        cfg.auto_compress_options.keyframe_interval_secs = 0;
        let err = validate_settings_draft(&cfg).expect_err("zero keyframe interval");
        assert!(
            err.contains("keyframe_interval_secs"),
            "unexpected error: {err}"
        );

        cfg.auto_compress_options.keyframe_interval_secs = 2;
        cfg.auto_compress_options.audio_bitrate_kbps = Some(32);
        let err = validate_settings_draft(&cfg).expect_err("audio bitrate too low");
        assert!(
            err.contains("audio_bitrate_kbps"),
            "unexpected error: {err}"
        );

        cfg.auto_compress_options.audio_bitrate_kbps = Some(128);
        validate_settings_draft(&cfg).expect("valid advanced auto-compress settings");
    }

    #[test]
    fn auto_compress_summary_reports_effective_and_unreachable_targets() {
        let mut cfg = AppConfig::default();
        cfg.auto_compress = true;

        // Basic target that fits: summary names the target and the realistic estimate.
        cfg.auto_compress_options.target_size_mb = 25.0;
        let summary = auto_compress_summary(&cfg);
        assert!(summary.contains("Fit within"), "summary: {summary}");
        assert!(summary.contains("25.0 MB"), "summary: {summary}");
        assert!(summary.contains("MP4"), "summary: {summary}");

        // Basic target below the minimum bitrate floor: explicit unreachable warning.
        cfg.auto_compress_options.target_size_mb = 1.0;
        cfg.buffer.duration_secs = 300;
        assert!(!cfg.auto_compress_target_reachable());
        let summary = auto_compress_summary(&cfg);
        assert!(summary.contains("not reachable"), "summary: {summary}");
        let warning = auto_compress_target_warning(&cfg);
        assert!(warning.contains("cannot reach"), "warning: {warning}");
        assert!(
            warning.contains(&AUTO_COMPRESS_MIN_VIDEO_KBPS.to_string()),
            "warning should mention the bitrate floor: {warning}"
        );

        // Advanced summary reflects the effective codec, container, and forced Opus audio.
        cfg.auto_compress_options.mode = AutoCompressMode::Advanced;
        cfg.auto_compress_options.codec = VideoCodec::Av1;
        cfg.auto_compress_options.bitrate_kbps = 6_000;
        cfg.auto_compress_options.resolution = ResolutionPreset::P720;
        cfg.auto_compress_options.fps = 24;
        cfg.auto_compress_options.keyframe_interval_secs = 1;
        cfg.auto_compress_options.audio_bitrate_kbps = Some(96);
        let summary = auto_compress_summary(&cfg);
        assert!(summary.contains("AV1"), "summary: {summary}");
        assert!(summary.contains(".webm"), "summary: {summary}");
        assert!(summary.contains("Opus"), "summary: {summary}");
        assert!(summary.contains("96 kbps"), "summary: {summary}");
        assert!(summary.contains("24 fps"), "summary: {summary}");
        assert!(summary.contains("1s GOP"), "summary: {summary}");
    }

    #[test]
    fn headless_smoke_renders_basic_and_advanced_auto_compress_states() {
        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);
        let config_path =
            PathBuf::from("/Users/test/Library/Application Support/cliprs/config.toml");
        let disconnected = NestripUiStatus::default();

        let mut basic = AppConfig::default();
        basic.auto_compress = true;
        basic.auto_compress_options.target_size_mb = 1.0;
        basic.buffer.duration_secs = 300;

        let mut advanced = AppConfig::default();
        advanced.auto_compress = true;
        advanced.auto_compress_options.mode = AutoCompressMode::Advanced;
        advanced.auto_compress_options.codec = VideoCodec::Av1;
        advanced.auto_compress_options.audio_bitrate_kbps = Some(96);

        for cfg in [basic, advanced] {
            let mut view = SettingsView::new(&cfg);
            view.section = Section::Storage;
            for (w, h) in [(1080.0, 800.0), (740.0, 620.0)] {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(BG_CANVAS))
                        .show(ui, |ui| {
                            let actions = view.show(ui, &cfg, &config_path, &disconnected);
                            assert!(actions.is_empty());
                        });
                });
                assert!(!output.shapes.is_empty());
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn detects_when_pipeline_restart_is_required() {
        let base = AppConfig::default();

        let mut ui_only = base.clone();
        ui_only.play_save_chime = !base.play_save_chime;
        ui_only.hotkeys.save_clip = "F8".to_string();
        ui_only.start_minimized = !base.start_minimized;
        ui_only.close_to_tray = !base.close_to_tray;
        ui_only.overlay.enabled = !base.overlay.enabled;
        ui_only.overlay.position = OverlayPosition::BottomRight;
        ui_only.nestrip.auto_upload = !base.nestrip.auto_upload;
        ui_only.nestrip.copy_url_on_upload = !base.nestrip.copy_url_on_upload;
        ui_only.nestrip.server = NestripServer::Beta;
        ui_only.nestrip.auth_mode = NestripAuthMode::ApiKey;
        ui_only.nestrip.client_id = "demo-client-id".to_string();
        assert!(!needs_pipeline_restart(&base, &ui_only));

        let mut mode = base.clone();
        mode.clip_everything = true;
        assert!(needs_pipeline_restart(&base, &mode));
        let mut storage = base.clone();
        storage.auto_compress = true;
        assert!(needs_pipeline_restart(&base, &storage));
        // Basic mode (default 25 MB target over 30s) derives bitrate from the target size.
        let expected_total_kbps = (25.0 * 8000.0 / 30.0) as u32;
        let expected_video_kbps =
            expected_total_kbps.saturating_sub(storage.active_audio_bitrate_kbps());
        assert_eq!(storage.video_bitrate_kbps(), expected_video_kbps);
        assert!(storage.estimated_clip_mb() < base.estimated_clip_mb());

        // Changing only the auto-compress options also requires a pipeline restart.
        let mut options_changed = base.clone();
        options_changed.auto_compress_options.target_size_mb = 50.0;
        assert!(needs_pipeline_restart(&base, &options_changed));

        let mut gop_changed = base.clone();
        gop_changed.auto_compress_options.keyframe_interval_secs = 1;
        assert!(needs_pipeline_restart(&base, &gop_changed));

        let mut audio_override_changed = base.clone();
        audio_override_changed
            .auto_compress_options
            .audio_bitrate_kbps = Some(128);
        assert!(needs_pipeline_restart(&base, &audio_override_changed));

        let mut encoder_changed = base.clone();
        encoder_changed.encoder.bitrate_kbps = 16_000;
        assert!(needs_pipeline_restart(&base, &encoder_changed));

        let mut buffer_changed = base.clone();
        buffer_changed.buffer.duration_secs = 60;
        assert!(needs_pipeline_restart(&base, &buffer_changed));

        let mut audio_changed = base.clone();
        audio_changed.audio.microphone.noise_suppression = !base.audio.microphone.noise_suppression;
        assert!(needs_pipeline_restart(&base, &audio_changed));
    }

    #[test]
    fn parses_and_formats_voice_chat_process_names() {
        let parsed =
            parse_process_name_list(" Discord.exe, , DiscordPTB.exe , ts3client_win64.exe ");
        assert_eq!(
            parsed,
            vec!["Discord.exe", "DiscordPTB.exe", "ts3client_win64.exe"]
        );
        assert_eq!(
            format_process_name_list(&parsed),
            "Discord.exe, DiscordPTB.exe, ts3client_win64.exe"
        );
    }

    #[test]
    fn formats_encoder_preferences_with_hw_and_sw_tags() {
        let detected = vec![
            EncoderDescriptor {
                id: "mf-h264-nvenc".to_string(),
                name: "NVIDIA H.264 Encoder MFT".to_string(),
                codec: VideoCodec::H264,
                vendor: EncoderVendor::Nvenc,
                preference: EncoderPreference::Nvenc,
                is_hardware: true,
            },
            EncoderDescriptor {
                id: "pure-rust-h264".to_string(),
                name: "Pure-Rust H.264 Fallback".to_string(),
                codec: VideoCodec::H264,
                vendor: EncoderVendor::Software,
                preference: EncoderPreference::Software,
                is_hardware: false,
            },
        ];

        assert_eq!(
            encoder_preference_label(EncoderPreference::Auto, &detected),
            "Auto · [HW] NVIDIA H.264 Encoder MFT"
        );
        assert_eq!(
            encoder_preference_label(EncoderPreference::Nvenc, &detected),
            "[HW] NVIDIA H.264 Encoder MFT"
        );
        assert_eq!(
            encoder_preference_label(EncoderPreference::Software, &detected),
            "[SW] Pure-Rust H.264 Fallback"
        );
    }

    #[test]
    fn truncates_long_paths_preserving_tail_safely() {
        let path = "/Users/alex/Library/Application Support/org.cliprs.cliprs/config.toml";
        let truncated = truncate_tail_chars(path, 20);
        assert!(truncated.starts_with('…'));
        assert!(truncated.ends_with("cliprs/config.toml"));
        assert_eq!(truncated.chars().count(), 20);
        assert_eq!(truncate_tail_chars("config.toml", 20), "config.toml");
    }

    #[test]
    fn headless_smoke_renders_settings_view_at_wide_and_narrow_widths() {
        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);
        let cfg = AppConfig::default();
        let config_path =
            PathBuf::from("/Users/test/Library/Application Support/cliprs/config.toml");
        let mut view = SettingsView::new(&cfg);
        let disconnected = NestripUiStatus::default();

        for (section, _) in SECTIONS {
            view.section = section;
            for (w, h) in [(1080.0, 800.0), (740.0, 620.0)] {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(BG_CANVAS))
                        .show(ui, |ui| {
                            let actions = view.show(ui, &cfg, &config_path, &disconnected);
                            assert!(actions.is_empty());
                        });
                });
                assert!(!output.shapes.is_empty());
                output.textures_delta.clear();
            }
        }
        view.open_sharing();
        // Exercise connected, connecting, API key, and error states in Cloud Upload card.
        let connected = NestripUiStatus {
            connected: true,
            connecting: false,
            verifying: false,
            loading_folders: false,
            username: Some("acepilot".to_string()),
            stats: Some(NestripFileStats {
                total_files: 42,
                total_size: 1_288_490_188,
                used_quota: 1_288_490_188,
                max_quota: 53_687_091_200,
            }),
            folders: vec![NestripFolder {
                id: "folder-1".to_string(),
                name: "Valorant".to_string(),
                slug: Some("valorant".to_string()),
                created_at: None,
                updated_at: None,
                file_count: 14,
                public: false,
            }],
            last_error: Some("Simulated token warning".to_string()),
        };
        let connecting = NestripUiStatus {
            connecting: true,
            ..NestripUiStatus::default()
        };

        // Exercise validation error pill, unbound hotkey pill, and invalid inline message paths.
        view.draft.hotkeys.save_clip = "Ctrl+NotAKey".to_string();
        view.draft.hotkeys.open_library.clear();
        view.audio_enum_error = Some("Simulated device scan warning".to_string());
        for (mode, status) in [
            (NestripAuthMode::OAuth, &connected),
            (NestripAuthMode::ApiKey, &connecting),
        ] {
            view.draft.nestrip.auth_mode = mode;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(740.0, 620.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let actions = view.show(ui, &cfg, &config_path, status);
                        assert!(actions.is_empty());
                    });
            });
            assert!(!output.shapes.is_empty());
            output.textures_delta.clear();
        }

        // Verify redacted Debug on secret-carrying SettingsAction variants.
        let secret_action = SettingsAction::SaveNestripSecrets {
            client_secret: "super-secret-oauth-val".to_string(),
            api_key: "super-secret-api-key".to_string(),
        };
        let debug_str = format!("{secret_action:?}");
        assert!(!debug_str.contains("super-secret-oauth-val"));
        assert!(!debug_str.contains("super-secret-api-key"));
        assert!(debug_str.contains("[REDACTED]"));

        // Verify quota summary formatting handles bounded, unbounded, and singular file counts.
        let bounded = NestripFileStats {
            total_files: 42,
            total_size: 1_288_490_188,
            used_quota: 1_288_490_188,
            max_quota: 53_687_091_200,
        };
        assert!(format_nestrip_quota_summary(&bounded).contains("42 files"));
        assert!(format_nestrip_quota_summary(&bounded).contains('/'));

        let unbounded = NestripFileStats {
            total_files: 1,
            total_size: 10_485_760,
            used_quota: 0,
            max_quota: 0,
        };
        assert_eq!(
            format_nestrip_quota_summary(&unbounded),
            "10.0 MB used · 1 file"
        );

        // Verify syncing & reverting secret fields keeps draft aligned with saved credentials.
        let creds = NestripCredentials {
            client_secret: "saved-secret".to_string(),
            api_key: "saved-key".to_string(),
            ..NestripCredentials::default()
        };
        view.sync_nestrip_credentials(&creds);
        view.nestrip_client_secret = "edited-secret".to_string();
        view.reset_from(&cfg);
        assert_eq!(view.nestrip_client_secret, "saved-secret");
        assert_eq!(view.nestrip_api_key, "saved-key");
    }

    #[test]
    fn settings_emits_apply_hotkeys_immediately_on_record_clear_and_default_reset() {
        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);

        let mut cfg = AppConfig::default();
        cfg.hotkeys.save_clip = "Alt+F10".to_string();
        cfg.hotkeys.toggle_recording = "Alt+F9".to_string();
        cfg.hotkeys.toggle_mic_mute = "Alt+M".to_string();
        cfg.hotkeys.open_library = "Alt+F11".to_string();

        let config_path = PathBuf::from("/tmp/cliprs_test_config.toml");
        let mut view = SettingsView::new(&cfg);
        let status = NestripUiStatus::default();

        view.section = Section::Hotkeys;
        let run_settings = |ctx: &egui::Context,
                            view: &mut SettingsView,
                            active: &AppConfig,
                            mut events: Vec<egui::Event>,
                            modifiers: egui::Modifiers|
         -> Vec<SettingsAction> {
            events.insert(0, egui::Event::ModifiersChanged(modifiers));
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 2600.0))),
                events,
                ..Default::default()
            };
            let mut emitted = Vec::new();
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        emitted = view.show(ui, active, &config_path, &status);
                    });
            });
            output.textures_delta.clear();
            emitted
        };

        let click_at = |ctx: &egui::Context,
                        view: &mut SettingsView,
                        active: &AppConfig,
                        pos: Pos2|
         -> Vec<SettingsAction> {
            let _ = run_settings(
                ctx,
                view,
                active,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                egui::Modifiers::NONE,
            );
            run_settings(
                ctx,
                view,
                active,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                egui::Modifiers::NONE,
            )
        };

        // Initial render so widgets register their exact rects.
        assert!(run_settings(&ctx, &mut view, &cfg, vec![], egui::Modifiers::NONE).is_empty());

        // Locate the Save Clip hotkey recorder widget directly via ctx memory/response rect by
        // scanning the rendered hotkey row region cleanly: render once more and find the exact
        // widget rect from `hotkey_recorder`'s persistent ID (`settings_hotkey_save_clip`).
        let mut save_clip_rect = Rect::NOTHING;
        let mut reset_btn_rect = Rect::NOTHING;
        let probe_input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 2600.0))),
            ..Default::default()
        };
        let mut probe_out = ctx.run_ui(probe_input, |ui| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_CANVAS))
                .show(ui, |ui| {
                    let _ = view.show(ui, &cfg, &config_path, &status);
                });
        });
        let reset_label = "Reset";
        let mut toggle_rec_rect = Rect::NOTHING;
        for clipped in &probe_out.shapes {
            if let egui::Shape::Text(text_shape) = &clipped.shape {
                let txt = text_shape.galley.text();
                if txt == "Alt+F10" {
                    save_clip_rect = clipped.shape.visual_bounding_rect();
                } else if txt == "Alt+F9" {
                    toggle_rec_rect = clipped.shape.visual_bounding_rect();
                } else if txt == reset_label {
                    reset_btn_rect = clipped.shape.visual_bounding_rect();
                }
            }
        }
        probe_out.textures_delta.clear();
        assert!(
            save_clip_rect.is_positive(),
            "expected Alt+F10 hotkey pill text in SettingsView"
        );
        assert!(
            toggle_rec_rect.is_positive(),
            "expected Alt+F9 hotkey pill text in SettingsView"
        );
        assert!(
            reset_btn_rect.is_positive(),
            "expected '{reset_label}' button text in SettingsView"
        );

        // 1. Click Save Clip pill -> enters recording mode.
        let click_actions = click_at(&ctx, &mut view, &cfg, save_clip_rect.center());
        assert!(click_actions.is_empty());
        assert!(components::is_recording_hotkey(&ctx));

        // 2. Press Option+K (Alt+K) -> IMMEDIATELY emits SettingsAction::ApplyHotkeys!
        let alt_mod = egui::Modifiers {
            alt: true,
            ..egui::Modifiers::NONE
        };
        let record_actions = run_settings(
            &ctx,
            &mut view,
            &cfg,
            vec![egui::Event::Key {
                key: egui::Key::K,
                physical_key: Some(egui::Key::K),
                pressed: true,
                repeat: false,
                modifiers: alt_mod,
            }],
            alt_mod,
        );
        assert!(!components::is_recording_hotkey(&ctx));
        let applied = record_actions.iter().find_map(|a| match a {
            SettingsAction::ApplyHotkeys(hk) => Some(hk.clone()),
            _ => None,
        });
        let applied = applied.expect("recording a valid hotkey must emit ApplyHotkeys immediately");
        assert_eq!(applied.save_clip, "Alt+K");
        cfg.hotkeys = applied;

        // 3. Duplicate hotkey must NOT emit ApplyHotkeys (stays blocked until resolved).
        let _ = click_at(&ctx, &mut view, &cfg, save_clip_rect.center());
        assert!(components::is_recording_hotkey(&ctx));
        let dup_actions = run_settings(
            &ctx,
            &mut view,
            &cfg,
            vec![egui::Event::Key {
                key: egui::Key::F9,
                physical_key: Some(egui::Key::F9),
                pressed: true,
                repeat: false,
                modifiers: alt_mod,
            }],
            alt_mod,
        );
        assert!(
            !dup_actions
                .iter()
                .any(|a| matches!(a, SettingsAction::ApplyHotkeys(_))),
            "duplicate hotkey must not emit ApplyHotkeys"
        );

        // 4. Clicking "Reset" IMMEDIATELY emits ApplyHotkeys with platform default.
        let reset_actions = click_at(&ctx, &mut view, &cfg, reset_btn_rect.center());
        let reset_applied = reset_actions.iter().find_map(|a| match a {
            SettingsAction::ApplyHotkeys(hk) => Some(hk.clone()),
            _ => None,
        });
        let reset_applied =
            reset_applied.expect("clicking Use default must emit ApplyHotkeys immediately");
        assert_eq!(reset_applied.save_clip, DEFAULT_SAVE_CLIP_HOTKEY);
        cfg.hotkeys = reset_applied;

        // 5. Clearing an optional hotkey (Backspace while recording) IMMEDIATELY emits ApplyHotkeys.
        let _ = click_at(&ctx, &mut view, &cfg, toggle_rec_rect.center());
        assert!(components::is_recording_hotkey(&ctx));
        let clear_actions = run_settings(
            &ctx,
            &mut view,
            &cfg,
            vec![egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: Some(egui::Key::Backspace),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        let cleared = clear_actions.iter().find_map(|a| match a {
            SettingsAction::ApplyHotkeys(hk) => Some(hk.clone()),
            _ => None,
        });
        let cleared =
            cleared.expect("clearing an optional hotkey must emit ApplyHotkeys immediately");
        assert!(cleared.toggle_recording.is_empty());
    }

    #[test]
    fn sticky_unsaved_bar_renders_when_pipeline_setting_dirty_and_saves_on_click() {
        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);

        let cfg = AppConfig::default();
        let config_path = PathBuf::from("/tmp/cliprs_sticky_test.toml");
        let mut view = SettingsView::new(&cfg);
        let status = NestripUiStatus::default();

        // Dirty a pipeline setting (encoder bitrate).
        view.draft.encoder.bitrate_kbps = 16_000;

        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 720.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_CANVAS))
                .show(ui, |ui| {
                    let actions = view.show(ui, &cfg, &config_path, &status);
                    assert!(actions.is_empty());
                });
        });

        let mut saw_unsaved_label = false;
        let mut save_apply_rect = Rect::NOTHING;
        for clipped in &out.shapes {
            if let egui::Shape::Text(text_shape) = &clipped.shape {
                let txt = text_shape.galley.text();
                if txt == "You have unsaved changes" {
                    saw_unsaved_label = true;
                } else if txt == "Save & Apply" {
                    save_apply_rect = clipped.shape.visual_bounding_rect();
                }
            }
        }
        out.textures_delta.clear();
        assert!(
            saw_unsaved_label,
            "sticky unsaved bar must display 'You have unsaved changes'"
        );
        assert!(
            save_apply_rect.is_positive(),
            "sticky unsaved bar must display 'Save & Apply' CTA"
        );
        assert!(
            save_apply_rect.bottom() <= 720.0,
            "sticky unsaved bar must sit visibly docked at bottom of viewport"
        );

        // Click "Save & Apply" -> emits ApplyConfig immediately.
        let click_pos = save_apply_rect.center();
        let mut emitted = Vec::new();
        for pressed in [true, false] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 720.0))),
                events: vec![
                    egui::Event::PointerMoved(click_pos),
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        emitted.extend(view.show(ui, &cfg, &config_path, &status));
                    });
            });
            out.textures_delta.clear();
        }
        assert!(
            emitted.iter().any(|a| matches!(
                a,
                SettingsAction::ApplyConfig(c) if c.encoder.bitrate_kbps == 16_000
            )),
            "clicking 'Save & Apply' on sticky bar must emit ApplyConfig"
        );
    }

    #[test]
    fn quality_preset_buttons_apply_expected_values_and_render_estimates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config.toml");
        let cfg = AppConfig::default();
        let status = NestripUiStatus::default();
        let mut view = SettingsView::new(&cfg);
        view.section = Section::Capture;

        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);

        // Render Settings once and locate each preset pill by its label text.
        let mut preset_rects: Vec<(&str, Rect)> = Vec::new();
        let mut saw_estimate = false;
        let run_frame = |view: &mut SettingsView, events: Vec<egui::Event>| -> egui::FullOutput {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 2400.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let _ = view.show(ui, &cfg, &config_path, &status);
                    });
            });
            out.textures_delta.clear();
            out
        };

        let _ = run_frame(&mut view, Vec::new());
        let out = run_frame(&mut view, Vec::new());
        for clipped in &out.shapes {
            if let egui::Shape::Text(t) = &clipped.shape {
                let s = t.galley.text();
                if matches!(s, "Low" | "Medium" | "High" | "Lossless") {
                    preset_rects.push((
                        match s {
                            "Low" => "Low",
                            "Medium" => "Medium",
                            "High" => "High",
                            _ => "Lossless",
                        },
                        clipped.shape.visual_bounding_rect(),
                    ));
                }
                if s.contains("Est. clip (30s)") {
                    saw_estimate = true;
                }
            }
        }
        assert!(
            saw_estimate,
            "Settings must show estimated clip space strip"
        );
        for expected in ["Low", "Medium", "High", "Lossless"] {
            assert!(
                preset_rects.iter().any(|(label, _)| *label == expected),
                "missing quality preset button '{expected}'"
            );
        }

        // Click each preset and confirm draft config updates immediately.
        let cases = [
            ("Low", QualityPreset::Low),
            ("Medium", QualityPreset::Medium),
            ("High", QualityPreset::High),
            ("Lossless", QualityPreset::Lossless),
        ];
        for (name, preset) in cases {
            let pos = preset_rects
                .iter()
                .find(|(l, _)| *l == name)
                .expect("preset rect")
                .1
                .center();
            for pressed in [true, false] {
                let _ = run_frame(
                    &mut view,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            assert_eq!(view.draft.detect_quality_preset(), Some(preset));
            assert_eq!(view.draft.capture.resolution, preset.resolution());
            assert_eq!(view.draft.capture.fps, preset.fps());
            assert_eq!(view.draft.encoder.bitrate_kbps, preset.bitrate_kbps());
        }
    }
}
