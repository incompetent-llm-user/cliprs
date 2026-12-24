//! Card surfaces, macOS inset settings groups/rows, thumbnail/video overlay pills,
//! status dots, and destructive confirmation modal dialog.

use egui::{
    Align, Align2, Area, Color32, Context, CornerRadius, FontId, Frame, Id, InnerResponse, Key,
    Layout, Margin, Order, Painter, Pos2, Rect, RichText, Sense, Shadow, Stroke, StrokeKind, Ui,
    Vec2,
};

use crate::ui::components::buttons::{destructive_button, primary_button, secondary_button};
use crate::ui::components::controls::text_field;
use crate::ui::components::icons::{paint_icon, Icon};
use crate::ui::theme::{
    font_medium, font_regular, font_semibold, format_bytes, ACCENT, ACCENT_BORDER, ACCENT_SOFT,
    BG_CARD, BG_SURFACE, BORDER_DIVIDER, BORDER_HOVER, BORDER_SUBTLE, CORNER_CARD, CORNER_CONTROL,
    CORNER_SM, DESTRUCTIVE, DESTRUCTIVE_BORDER, DESTRUCTIVE_SOFT, IMAGE_OUTLINE, MODAL_BACKDROP,
    SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_5, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};

/// Inset dark card container (`#15171C`, `12px` radius, `1px` subtle hairline border).
pub fn inset_card<R>(
    ui: &mut Ui,
    padding: f32,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> InnerResponse<R> {
    let pad = padding.round().clamp(0.0, i8::MAX as f32) as i8;
    Frame::NONE
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CORNER_CARD)
        .inner_margin(Margin::same(pad))
        .shadow(Shadow::NONE)
        .show(ui, add_contents)
}

/// Elevated dark card container (`#1C1F26`, `12px` radius, `1px` subtle hairline border).
pub fn elevated_card<R>(
    ui: &mut Ui,
    padding: f32,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> InnerResponse<R> {
    let pad = padding.round().clamp(0.0, i8::MAX as f32) as i8;
    Frame::NONE
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CORNER_CARD)
        .inner_margin(Margin::same(pad))
        .shadow(Shadow::NONE)
        .show(ui, add_contents)
}

/// macOS-style inset settings group: crisp group header above a rounded `#15171C` card
/// containing vertically stacked rows separated by [`settings_divider`] hairlines.
pub fn settings_group(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    add_rows: impl FnOnce(&mut Ui),
) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;

        // Group heading above the inset card.
        ui.horizontal(|ui| {
            ui.add_space(SPACE_1);
            ui.label(
                RichText::new(title)
                    .font(font_semibold(17.0))
                    .color(TEXT_PRIMARY),
            );
            if let Some(sub) = subtitle {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(SPACE_1);
                    ui.label(
                        RichText::new(sub)
                            .font(font_regular(11.5))
                            .color(TEXT_MUTED),
                    );
                });
            }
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

/// Hairline horizontal divider separating sibling [`settings_row`] entries inside a [`settings_group`].
pub fn settings_divider(ui: &mut Ui) {
    let width = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().hline(
            rect.left()..=rect.right(),
            rect.center().y,
            Stroke::new(1.0, BORDER_DIVIDER),
        );
    }
}

/// Aligned two-column settings row: left title + optional muted description, right-aligned control,
/// and crisp `10px` vertical breathing room.
pub fn settings_row(
    ui: &mut Ui,
    title: &str,
    description: Option<&str>,
    add_control: impl FnOnce(&mut Ui),
) {
    settings_row_impl(ui, title, description, None, add_control);
}

/// Variant of [`settings_row`] with an always-visible muted note beneath the control column,
/// used when a setting's effect is too important to hide in a hover-only tooltip.
pub fn settings_row_with_note(
    ui: &mut Ui,
    title: &str,
    description: Option<&str>,
    note: &str,
    add_control: impl FnOnce(&mut Ui),
) {
    settings_row_impl(ui, title, description, Some(note), add_control);
}

fn settings_row_impl(
    ui: &mut Ui,
    title: &str,
    description: Option<&str>,
    note: Option<&str>,
    add_control: impl FnOnce(&mut Ui),
) {
    const ROW_PAD_Y: f32 = 10.0;
    ui.add_space(ROW_PAD_Y);

    let full_w = ui.available_width().max(160.0);
    let title_w = ui
        .painter()
        .layout_no_wrap(title.to_owned(), font_medium(13.0), TEXT_PRIMARY)
        .size()
        .x;
    let desc_w = description.map_or(0.0, |d| {
        ui.painter()
            .layout_no_wrap(d.to_owned(), font_regular(12.0), TEXT_SECONDARY)
            .size()
            .x
    });
    let max_left_w = ((full_w - SPACE_4) * 0.56).max(120.0);
    let left_w = title_w.max(desc_w).min(max_left_w);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = SPACE_3;

        let label = RichText::new(title)
            .font(font_medium(13.0))
            .color(TEXT_PRIMARY);
        if let Some(desc) = description {
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 0.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_max_width(left_w);
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.label(label);
                    ui.label(
                        RichText::new(desc)
                            .font(font_regular(12.0))
                            .color(TEXT_SECONDARY),
                    );
                },
            );
        } else {
            ui.label(label);
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            add_control(ui);
        });
    });

    if let Some(note) = note {
        ui.add_space(3.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(note)
                    .font(font_regular(11.5))
                    .color(TEXT_MUTED),
            );
        });
    }

    ui.add_space(ROW_PAD_Y);
}

/// Paint a crisp translucent pill badge anchored over a thumbnail or video stage.
///
/// Includes a subtle `1px` pure-white `10%` inset outline (`IMAGE_OUTLINE`) so the pill stays
/// legible over both bright and dark video frames.
pub fn overlay_pill(
    painter: &Painter,
    pos: Pos2,
    anchor: Align2,
    text: &str,
    font: FontId,
    text_color: Color32,
    bg_color: Color32,
) -> Rect {
    let galley = painter.layout_no_wrap(text.to_owned(), font, text_color);
    let pad = Vec2::new(8.0, 3.5);
    let pill_rect = anchor.anchor_size(pos, galley.size() + pad * 2.0);
    painter.rect(
        pill_rect,
        CORNER_SM,
        bg_color,
        Stroke::new(1.0, IMAGE_OUTLINE),
        StrokeKind::Inside,
    );
    painter.galley(pill_rect.center() - galley.size() * 0.5, galley, text_color);
    pill_rect
}

/// Paint a crisp status indicator dot with an optional soft translucent halo.
pub fn status_dot(painter: &Painter, center: Pos2, color: Color32, halo: bool) {
    if halo {
        let halo_color = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 52);
        painter.circle_filled(center, 7.0, halo_color);
    }
    painter.circle_filled(center, 3.5, color);
}

/// Paint a `1px` inset pure-white `10%` outline around content thumbnails and video frames
/// (per `better-ui` image-outline rules — never tinted or accent-colored).
pub fn paint_image_outline(painter: &Painter, rect: Rect, corner_radius: CornerRadius) {
    painter.rect_stroke(
        rect,
        corner_radius,
        Stroke::new(1.0, IMAGE_OUTLINE),
        StrokeKind::Inside,
    );
}

/// Centered dimmed-backdrop confirmation modal for permanently deleting a clip from disk.
///
/// Returns:
/// - `Some(true)` if the user clicked **"Delete clip"**
/// - `Some(false)` if the user clicked **"Cancel"**, pressed `Escape`, or clicked the backdrop
/// - `None` while the dialog stays open
pub fn confirm_delete_modal(ctx: &Context, filename: &str) -> Option<bool> {
    let mut decision: Option<bool> = None;
    let screen = ctx.content_rect();

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        return Some(false);
    }

    // Dimmed full-screen scrim capturing clicks behind the modal.
    let backdrop_resp = Area::new(Id::unique("cliprs_confirm_delete_backdrop"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, MODAL_BACKDROP);
            resp
        })
        .inner;

    if backdrop_resp.clicked() {
        decision = Some(false);
    }

    // Centered modal card rendered on top of the scrim.
    Area::new(Id::unique("cliprs_confirm_delete_dialog"))
        .order(Order::Tooltip)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            Frame::NONE
                .fill(BG_SURFACE)
                .stroke(Stroke::new(1.0, BORDER_HOVER))
                .corner_radius(CORNER_CARD)
                .inner_margin(Margin::same(SPACE_5 as i8))
                .shadow(Shadow::NONE)
                .show(ui, |ui| {
                    ui.set_width(368.0);
                    ui.spacing_mut().item_spacing = Vec2::new(SPACE_2, 0.0);

                    // Icon badge + Title
                    ui.horizontal(|ui| {
                        let (badge_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                        ui.painter().rect(
                            badge_rect,
                            CORNER_CONTROL,
                            DESTRUCTIVE_SOFT,
                            Stroke::new(1.0, DESTRUCTIVE_BORDER),
                            StrokeKind::Inside,
                        );
                        paint_icon(
                            ui.painter(),
                            Rect::from_center_size(badge_rect.center(), Vec2::splat(16.0)),
                            Icon::Trash,
                            DESTRUCTIVE,
                            1.65,
                        );
                        ui.add_space(SPACE_1);
                        ui.label(
                            RichText::new("Delete clip")
                                .font(font_semibold(15.5))
                                .color(TEXT_PRIMARY),
                        );
                    });

                    ui.add_space(SPACE_3);

                    ui.label(
                        RichText::new(filename)
                            .font(font_medium(13.0))
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(SPACE_1);
                    ui.label(
                        RichText::new("This permanently removes the file from disk.")
                            .font(font_regular(12.5))
                            .color(TEXT_SECONDARY),
                    );

                    ui.add_space(SPACE_5);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        if destructive_button(ui, Some(Icon::Trash), "Delete clip").clicked() {
                            decision = Some(true);
                        }
                        if secondary_button(ui, None, "Cancel").clicked() {
                            decision = Some(false);
                        }
                    });
                });
        });

    decision
}

/// User choice at the ask-on-cap storage prompt ([`storage_cap_modal`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageCapChoice {
    /// Delete the oldest clips until the new clip fits, then retry the save.
    DiscardOldest,
    /// Temporarily override the limit for this session, then retry the save.
    OverrideSession,
    /// Cancel the save.
    Cancel,
}

/// Centered dimmed-backdrop modal shown when a clip save would exceed the configured
/// storage cap and `storage.on_cap = "ask"`.
///
/// Returns:
/// - `Some(StorageCapChoice::DiscardOldest)` / `Some(StorageCapChoice::OverrideSession)` when
///   the user picks a resolution
/// - `Some(StorageCapChoice::Cancel)` on **Cancel**, `Escape`, or backdrop click
/// - `None` while the dialog stays open
pub fn storage_cap_modal(
    ctx: &Context,
    usage_bytes: u64,
    cap_bytes: u64,
) -> Option<StorageCapChoice> {
    let mut decision: Option<StorageCapChoice> = None;
    let screen = ctx.content_rect();

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        return Some(StorageCapChoice::Cancel);
    }

    // Dimmed full-screen scrim capturing clicks behind the modal.
    let backdrop_resp = Area::new(Id::unique("cliprs_storage_cap_backdrop"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, MODAL_BACKDROP);
            resp
        })
        .inner;

    if backdrop_resp.clicked() {
        decision = Some(StorageCapChoice::Cancel);
    }

    // Centered modal card rendered on top of the scrim.
    Area::new(Id::unique("cliprs_storage_cap_dialog"))
        .order(Order::Tooltip)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            Frame::NONE
                .fill(BG_SURFACE)
                .stroke(Stroke::new(1.0, BORDER_HOVER))
                .corner_radius(CORNER_CARD)
                .inner_margin(Margin::same(SPACE_5 as i8))
                .shadow(Shadow::NONE)
                .show(ui, |ui| {
                    ui.set_width(400.0);
                    ui.spacing_mut().item_spacing = Vec2::new(SPACE_2, 0.0);

                    // Icon badge + Title
                    ui.horizontal(|ui| {
                        let (badge_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                        ui.painter().rect(
                            badge_rect,
                            CORNER_CONTROL,
                            ACCENT_SOFT,
                            Stroke::new(1.0, ACCENT_BORDER),
                            StrokeKind::Inside,
                        );
                        paint_icon(
                            ui.painter(),
                            Rect::from_center_size(badge_rect.center(), Vec2::splat(16.0)),
                            Icon::HardDrive,
                            ACCENT,
                            1.65,
                        );
                        ui.add_space(SPACE_1);
                        ui.label(
                            RichText::new("Storage limit reached")
                                .font(font_semibold(15.5))
                                .color(TEXT_PRIMARY),
                        );
                    });

                    ui.add_space(SPACE_3);

                    ui.label(
                        RichText::new(format!(
                            "Saved clips use {} of {}.",
                            format_bytes(usage_bytes),
                            format_bytes(cap_bytes)
                        ))
                        .font(font_medium(13.0))
                        .color(TEXT_PRIMARY),
                    );
                    ui.add_space(SPACE_1);
                    ui.label(
                        RichText::new(
                            "Free up space by discarding the oldest clips, temporarily override \
                             the limit for this session, or cancel this save.",
                        )
                        .font(font_regular(12.5))
                        .color(TEXT_SECONDARY),
                    );

                    ui.add_space(SPACE_5);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        if destructive_button(ui, Some(Icon::Trash), "Discard oldest").clicked() {
                            decision = Some(StorageCapChoice::DiscardOldest);
                        }
                        if secondary_button(ui, None, "Override limit").clicked() {
                            decision = Some(StorageCapChoice::OverrideSession);
                        }
                        if secondary_button(ui, None, "Cancel").clicked() {
                            decision = Some(StorageCapChoice::Cancel);
                        }
                    });
                });
        });

    decision
}

/// Centered dimmed-backdrop modal dialog for safely renaming a clip file stem.
///
/// Automatically focuses the filename input on first open. Supports `Enter` to confirm (when
/// `validation_error` is `None`), and `Escape` or backdrop click to cancel.
///
/// Returns:
/// - `Some(true)` if the user confirmed the rename
/// - `Some(false)` if the user cancelled
/// - `None` while the dialog stays open
pub fn rename_clip_modal(
    ctx: &Context,
    stem: &mut String,
    validation_error: Option<&str>,
) -> Option<bool> {
    let mut decision: Option<bool> = None;
    let screen = ctx.content_rect();
    let focus_key = Id::unique("cliprs_rename_modal_focused");

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        ctx.data_mut(|d| d.insert_temp(focus_key, false));
        return Some(false);
    }

    let backdrop_resp = Area::new(Id::unique("cliprs_rename_clip_backdrop"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, MODAL_BACKDROP);
            resp
        })
        .inner;

    if backdrop_resp.clicked() {
        decision = Some(false);
    }

    let can_confirm = validation_error.is_none() && !stem.trim().is_empty();

    Area::new(Id::unique("cliprs_rename_clip_dialog"))
        .order(Order::Tooltip)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            Frame::NONE
                .fill(BG_SURFACE)
                .stroke(Stroke::new(1.0, BORDER_HOVER))
                .corner_radius(CORNER_CARD)
                .inner_margin(Margin::same(SPACE_5 as i8))
                .shadow(Shadow::NONE)
                .show(ui, |ui| {
                    ui.set_width(384.0);
                    ui.spacing_mut().item_spacing = Vec2::new(SPACE_2, 0.0);

                    // Icon badge + Title
                    ui.horizontal(|ui| {
                        let (badge_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                        ui.painter().rect(
                            badge_rect,
                            CORNER_CONTROL,
                            ACCENT_SOFT,
                            Stroke::new(1.0, ACCENT_BORDER),
                            StrokeKind::Inside,
                        );
                        paint_icon(
                            ui.painter(),
                            Rect::from_center_size(badge_rect.center(), Vec2::splat(16.0)),
                            Icon::Pencil,
                            ACCENT,
                            1.65,
                        );
                        ui.add_space(SPACE_1);
                        ui.label(
                            RichText::new("Rename clip")
                                .font(font_semibold(15.5))
                                .color(TEXT_PRIMARY),
                        );
                    });

                    ui.add_space(SPACE_3);

                    ui.label(
                        RichText::new("Enter a new clip name (.mp4 is appended automatically).")
                            .font(font_regular(12.5))
                            .color(TEXT_SECONDARY),
                    );

                    ui.add_space(SPACE_3);

                    let field_w = ui.available_width();
                    let input_resp = text_field(ui, stem, "Clip name", field_w, false);

                    let already_focused =
                        ctx.data(|d| d.get_temp::<bool>(focus_key).unwrap_or(false));
                    if !already_focused {
                        input_resp.request_focus();
                        ctx.data_mut(|d| d.insert_temp(focus_key, true));
                    }

                    if can_confirm && ctx.input(|i| i.key_pressed(Key::Enter)) {
                        decision = Some(true);
                    }

                    if let Some(err) = validation_error {
                        ui.add_space(SPACE_2);
                        ui.label(
                            RichText::new(err)
                                .font(font_regular(11.5))
                                .color(DESTRUCTIVE),
                        );
                    }

                    ui.add_space(SPACE_5);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        let confirm_resp = ui
                            .add_enabled_ui(can_confirm, |ui| {
                                primary_button(ui, Some(Icon::Check), "Rename")
                            })
                            .inner;
                        if can_confirm && confirm_resp.clicked() {
                            decision = Some(true);
                        }
                        if secondary_button(ui, None, "Cancel").clicked() {
                            decision = Some(false);
                        }
                    });
                });
        });

    if decision.is_some() {
        ctx.data_mut(|d| d.insert_temp(focus_key, false));
    }

    decision
}
