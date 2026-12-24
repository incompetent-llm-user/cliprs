//! Custom macOS-inspired interactive controls: animated toggle switch, segmented control,
//! sleek precision slider, custom floating dropdown menu (zero stock `ComboBox`),
//! search input with clear button, hotkey keycap badge, and styled text field.

use std::ops::RangeInclusive;

use egui::{
    Align, Align2, AsIdSalt, Color32, Context, CursorIcon, Event, EventFilter, Frame, Id, Key,
    Layout, Margin, Modifiers, PointerButton, Popup, PopupCloseBehavior, Pos2, Rect, Response,
    RichText, ScrollArea, Sense, Shadow, Shape, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, Vec2,
};

use crate::hotkey::canonicalize_hotkey;

use crate::ui::components::icons::{paint_icon, Icon};
use crate::ui::theme::{
    font_medium, font_mono, font_regular, ACCENT, ACCENT_BORDER, ACCENT_HOVER, ACCENT_SOFT,
    BG_CONTROL, BG_CONTROL_ACTIVE, BG_CONTROL_HOVER, BG_INPUT, BG_SURFACE, BORDER_FOCUS,
    BORDER_HOVER, BORDER_SUBTLE, CORNER_CONTROL, CORNER_PANEL, CORNER_PILL, CORNER_SM, TEXT_MUTED,
    TEXT_PRIMARY, TEXT_SECONDARY, TOGGLE_TRACK_OFF,
};

const CONTROL_HEIGHT: f32 = 32.0;

/// macOS-style `36×20` animated pill toggle switch (`#3B82F6` on, `#262A34` off).
pub fn toggle_switch(ui: &mut Ui, value: &mut bool) -> Response {
    let enabled = ui.is_enabled();
    let desired_size = Vec2::new(36.0, 20.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(desired_size, sense);
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    if enabled && response.clicked() {
        *value = !*value;
        response.mark_changed();
    }

    if ui.is_rect_visible(rect) {
        let on_t = ui.ctx().animate_bool_responsive(response.id, *value);
        let hover_t = ui
            .ctx()
            .animate_bool_responsive(response.id.with("hover"), enabled && response.hovered());

        let off_fill = TOGGLE_TRACK_OFF.lerp_to_gamma(BG_CONTROL_ACTIVE, hover_t * 0.5);
        let on_fill = ACCENT.lerp_to_gamma(ACCENT_HOVER, hover_t * 0.6);
        let mut track_fill = off_fill.lerp_to_gamma(on_fill, on_t);
        let mut thumb_fill = Color32::WHITE.lerp_to_gamma(crate::ui::theme::BG_CANVAS, on_t);
        let border = if response.has_focus() {
            BORDER_FOCUS
        } else {
            BORDER_SUBTLE.lerp_to_gamma(
                Color32::from_rgba_unmultiplied_const(255, 255, 255, 28),
                on_t,
            )
        };

        if !enabled {
            track_fill = track_fill.gamma_multiply(0.45);
            thumb_fill = thumb_fill.gamma_multiply(0.55);
        }

        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_PILL,
            track_fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );

        let thumb_radius = 7.5;
        let min_x = rect.left() + 10.0;
        let max_x = rect.right() - 10.0;
        let cx = egui::lerp(min_x..=max_x, on_t);
        painter.circle_filled(Pos2::new(cx, rect.center().y), thumb_radius, thumb_fill);
    }

    response
}

/// Recessed segmented control (`#121419` track, `#242832` active thumb with crisp hairline).
///
/// Returns `true` when the selected value changed.
pub fn segmented_control<T: Copy + PartialEq>(
    ui: &mut Ui,
    id_salt: impl AsIdSalt,
    value: &mut T,
    options: &[(T, &str)],
) -> bool {
    if options.is_empty() {
        return false;
    }

    let enabled = ui.is_enabled();
    let base_id = ui.make_persistent_id(id_salt);
    let pad = 3.0;
    let seg_height = 26.0;
    let total_height = seg_height + pad * 2.0;

    let mut seg_widths = Vec::with_capacity(options.len());
    let mut total_w = pad * 2.0;
    for &(_, label) in options {
        let g = ui
            .painter()
            .layout_no_wrap(label.to_owned(), font_medium(12.0), TEXT_PRIMARY);
        let w = (g.size().x + 20.0).max(46.0);
        seg_widths.push(w);
        total_w += w;
    }

    let (track_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, total_height), Sense::hover());
    let mut changed = false;

    if ui.is_rect_visible(track_rect) {
        let painter = ui.painter();
        painter.rect(
            track_rect,
            CORNER_CONTROL,
            BG_INPUT,
            Stroke::new(1.0, BORDER_SUBTLE),
            StrokeKind::Inside,
        );

        let active_border = Color32::from_rgba_unmultiplied_const(255, 255, 255, 31);
        let mut x = track_rect.left() + pad;

        for (idx, (&(opt_val, label), &seg_w)) in options.iter().zip(&seg_widths).enumerate() {
            let seg_rect = Rect::from_min_size(
                Pos2::new(x, track_rect.top() + pad),
                Vec2::new(seg_w, seg_height),
            );
            let seg_id = base_id.with(idx);
            let sense = if enabled {
                Sense::click()
            } else {
                Sense::hover()
            };
            let resp = ui.interact(seg_rect, seg_id, sense);
            if enabled && resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if enabled && resp.clicked() && *value != opt_val {
                *value = opt_val;
                changed = true;
            }

            let selected = *value == opt_val;
            let hover_t = ui
                .ctx()
                .animate_bool_responsive(seg_id.with("hover"), enabled && resp.hovered());

            if selected {
                let fill = if enabled {
                    BG_CONTROL_HOVER
                } else {
                    BG_CONTROL.gamma_multiply(0.6)
                };
                let stroke_col = if enabled {
                    active_border
                } else {
                    BORDER_SUBTLE
                };
                painter.rect(
                    seg_rect,
                    CORNER_SM,
                    fill,
                    Stroke::new(1.0, stroke_col),
                    StrokeKind::Inside,
                );
            } else if hover_t > 0.01 {
                painter.rect_filled(
                    seg_rect,
                    CORNER_SM,
                    BG_CONTROL.gamma_multiply(hover_t * 0.55),
                );
            }

            let fg = if !enabled {
                TEXT_MUTED.gamma_multiply(0.6)
            } else if selected {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY.lerp_to_gamma(TEXT_PRIMARY, hover_t)
            };

            let galley = painter.layout_no_wrap(label.to_owned(), font_medium(12.0), fg);
            painter.galley(seg_rect.center() - galley.size() * 0.5, galley, fg);

            x += seg_w;
        }
    }

    changed
}

/// Custom precision horizontal slider: `4px` rounded track, `#3B82F6` active fill,
/// and crisp `12px` white thumb expanding subtly on hover/drag.
///
/// Automatically renders in a dimmed muted treatment when the enclosing `Ui` is disabled.
pub fn sleek_slider(
    ui: &mut Ui,
    id_salt: impl AsIdSalt,
    value: &mut f32,
    range: RangeInclusive<f32>,
    width: f32,
) -> Response {
    let enabled = ui.is_enabled();
    let id = ui.make_persistent_id(id_salt);
    let desired = Vec2::new(width.max(48.0), 24.0);
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    let sense = if enabled {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let mut response = ui.interact(rect, id, sense);

    let min_v = *range.start();
    let max_v = *range.end();
    let span = (max_v - min_v).max(f32::EPSILON);

    let pad_x = 7.0;
    let rail_left = rect.left() + pad_x;
    let rail_right = (rect.right() - pad_x).max(rail_left + 1.0);
    let rail_w = rail_right - rail_left;

    if enabled && (response.hovered() || response.dragged()) {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    if enabled && (response.dragged() || response.clicked()) {
        if let Some(pos) = response.interact_pointer_pos() {
            let t = ((pos.x - rail_left) / rail_w).clamp(0.0, 1.0);
            let next = min_v + t * span;
            if (next - *value).abs() > f32::EPSILON {
                *value = next;
                response.mark_changed();
            }
        }
    }

    // Keyboard nudging when focused.
    if enabled && response.has_focus() {
        let step = span * 0.02;
        if ui.input(|i| i.key_pressed(Key::ArrowLeft)) {
            *value = (*value - step).clamp(min_v, max_v);
            response.mark_changed();
        } else if ui.input(|i| i.key_pressed(Key::ArrowRight)) {
            *value = (*value + step).clamp(min_v, max_v);
            response.mark_changed();
        }
    }

    if ui.is_rect_visible(rect) {
        let norm = ((*value - min_v) / span).clamp(0.0, 1.0);
        let thumb_x = rail_left + norm * rail_w;
        let cy = rect.center().y;

        let active_t = ui.ctx().animate_bool_responsive(
            id.with("active"),
            enabled && (response.hovered() || response.dragged()),
        );

        let painter = ui.painter();

        // Full recessed rail (4px tall).
        let rail_rect = Rect::from_min_max(
            Pos2::new(rail_left, cy - 2.0),
            Pos2::new(rail_right, cy + 2.0),
        );
        let rail_bg = if enabled { TOGGLE_TRACK_OFF } else { BG_INPUT };
        painter.rect_filled(rail_rect, CORNER_PILL, rail_bg);

        // Filled active portion.
        if thumb_x > rail_left + 0.5 {
            let fill_rect =
                Rect::from_min_max(Pos2::new(rail_left, cy - 2.0), Pos2::new(thumb_x, cy + 2.0));
            let active_fill = if enabled {
                ACCENT.lerp_to_gamma(ACCENT_HOVER, active_t * 0.5)
            } else {
                TEXT_MUTED.gamma_multiply(0.45)
            };
            painter.rect_filled(fill_rect, CORNER_PILL, active_fill);
        }

        // Crisp 12px white thumb expanding subtly to 14px on hover/drag.
        let thumb_radius = egui::lerp(6.0..=7.0, active_t);
        let thumb_center = Pos2::new(thumb_x, cy);
        if response.has_focus() && enabled {
            painter.circle_stroke(
                thumb_center,
                thumb_radius + 2.5,
                Stroke::new(1.5, BORDER_FOCUS),
            );
        }
        let thumb_color = if enabled {
            Color32::WHITE
        } else {
            TEXT_SECONDARY.gamma_multiply(0.5)
        };
        painter.circle(
            thumb_center,
            thumb_radius,
            thumb_color,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied_const(14, 15, 18, 120)),
        );
    }

    response
}

/// Custom floating dropdown select menu (`#1C1F26` trigger + `#15171C` floating popup with
/// hairline border and `Icon::Check` on the active option). Zero stock `ComboBox`.
///
/// Returns `true` when `selected` changes.
pub fn dropdown_select<T: Clone + PartialEq>(
    ui: &mut Ui,
    id_salt: impl AsIdSalt,
    selected: &mut T,
    selected_label: &str,
    options: &[(T, String)],
    width: f32,
) -> bool {
    let enabled = ui.is_enabled();
    let trigger_id = ui.make_persistent_id(id_salt);
    let popup_id = trigger_id.with("popup");
    let is_open = Popup::is_id_open(ui.ctx(), popup_id);

    let w = width.max(96.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT), Sense::hover());
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let response = ui.interact(rect, trigger_id, sense);
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(rect) {
        let hover_t = ui
            .ctx()
            .animate_bool_responsive(trigger_id.with("hover"), enabled && response.hovered());

        let (bg, border, text_col, chevron_col) = if !enabled {
            (
                BG_CONTROL.gamma_multiply(0.55),
                BORDER_SUBTLE.gamma_multiply(0.55),
                TEXT_MUTED.gamma_multiply(0.6),
                TEXT_MUTED.gamma_multiply(0.5),
            )
        } else if is_open {
            (BG_CONTROL_HOVER, BORDER_FOCUS, TEXT_PRIMARY, TEXT_PRIMARY)
        } else {
            (
                BG_CONTROL.lerp_to_gamma(BG_CONTROL_HOVER, hover_t),
                BORDER_SUBTLE.lerp_to_gamma(BORDER_HOVER, hover_t),
                TEXT_PRIMARY,
                TEXT_SECONDARY.lerp_to_gamma(TEXT_PRIMARY, hover_t),
            )
        };

        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_CONTROL,
            bg,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                CORNER_CONTROL,
                Stroke::new(1.5, BORDER_FOCUS),
                StrokeKind::Inside,
            );
        }

        // Clipped label area leaving clean space for trailing chevron.
        let label_clip = Rect::from_min_max(
            Pos2::new(rect.left() + 11.0, rect.top() + 2.0),
            Pos2::new(
                (rect.right() - 28.0).max(rect.left() + 12.0),
                rect.bottom() - 2.0,
            ),
        );
        let label_painter = painter.with_clip_rect(label_clip);
        let galley =
            label_painter.layout_no_wrap(selected_label.to_owned(), font_medium(12.5), text_col);
        label_painter.galley(
            Pos2::new(label_clip.left(), rect.center().y - galley.size().y * 0.5),
            galley,
            text_col,
        );

        // Trailing vector ChevronDown
        let chevron_rect = Rect::from_center_size(
            Pos2::new(rect.right() - 15.0, rect.center().y),
            Vec2::splat(14.0),
        );
        paint_icon(painter, chevron_rect, Icon::ChevronDown, chevron_col, 1.6);
    }

    if !enabled {
        return false;
    }

    let mut changed = false;
    let menu_frame = Frame::NONE
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0, BORDER_HOVER))
        .corner_radius(CORNER_PANEL)
        .inner_margin(Margin::same(4))
        .shadow(Shadow::NONE);

    let popup = Popup::from_toggle_button_response(&response)
        .id(popup_id)
        .width(w)
        .gap(4.0)
        .frame(menu_frame)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside);

    popup.show(|ui| {
        ui.set_min_width((w - 8.0).max(80.0));
        ui.spacing_mut().item_spacing = Vec2::new(0.0, 2.0);

        let needs_scroll = options.len() > 7;
        let mut render_items = |ui: &mut Ui| {
            for (idx, (opt_val, opt_label)) in options.iter().enumerate() {
                let item_w = ui.available_width().max(80.0);
                let (item_rect, _) =
                    ui.allocate_exact_size(Vec2::new(item_w, 30.0), Sense::hover());
                let item_id = popup_id.with(idx);
                let item_resp = ui.interact(item_rect, item_id, Sense::click());
                if item_resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }

                let is_selected = *selected == *opt_val;
                let hover_t = ui
                    .ctx()
                    .animate_bool_responsive(item_id.with("hover"), item_resp.hovered());

                let row_bg = if item_resp.is_pointer_button_down_on() {
                    BG_CONTROL_ACTIVE
                } else if hover_t > 0.01 {
                    BG_CONTROL_HOVER.gamma_multiply(hover_t)
                } else if is_selected {
                    BG_CONTROL.gamma_multiply(0.55)
                } else {
                    Color32::TRANSPARENT
                };

                let p = ui.painter();
                if row_bg != Color32::TRANSPARENT {
                    p.rect_filled(item_rect, CORNER_SM, row_bg);
                }

                let text_col = if is_selected {
                    TEXT_PRIMARY
                } else {
                    TEXT_SECONDARY.lerp_to_gamma(TEXT_PRIMARY, hover_t)
                };
                let font = if is_selected {
                    font_medium(12.5)
                } else {
                    font_regular(12.5)
                };

                let text_clip = Rect::from_min_max(
                    Pos2::new(item_rect.left() + 8.0, item_rect.top() + 2.0),
                    Pos2::new(
                        (item_rect.right() - 26.0).max(item_rect.left() + 10.0),
                        item_rect.bottom() - 2.0,
                    ),
                );
                let tp = p.with_clip_rect(text_clip);
                let g = tp.layout_no_wrap(opt_label.clone(), font, text_col);
                tp.galley(
                    Pos2::new(text_clip.left(), item_rect.center().y - g.size().y * 0.5),
                    g,
                    text_col,
                );

                if is_selected {
                    let check_rect = Rect::from_center_size(
                        Pos2::new(item_rect.right() - 14.0, item_rect.center().y),
                        Vec2::splat(14.0),
                    );
                    paint_icon(p, check_rect, Icon::Check, ACCENT, 1.85);
                }

                if item_resp.clicked() {
                    if *selected != *opt_val {
                        *selected = opt_val.clone();
                        changed = true;
                    }
                    Popup::close_id(ui.ctx(), popup_id);
                }
            }
        };

        if needs_scroll {
            ScrollArea::vertical()
                .id_salt(popup_id.with("scroll"))
                .max_height(228.0)
                .auto_shrink([false, true])
                .show(ui, |ui| render_items(ui));
        } else {
            render_items(ui);
        }
    });

    changed
}

/// Compact circular info button that opens a clickable, on-demand help popup.
///
/// Unlike hover-only hints, the button keeps a visible hairline outline at rest so the
/// explanation is discoverable; the popup keeps long-form copy out of the default view.
pub fn help_popup(
    ui: &mut Ui,
    id_salt: impl AsIdSalt,
    tooltip: &str,
    heading: &str,
    body: &str,
) -> Response {
    const BUTTON_SIZE: f32 = 20.0;
    const POPUP_WIDTH: f32 = 360.0;
    const POPUP_PAD: f32 = 12.0;

    let id = ui.make_persistent_id(id_salt);
    let popup_id = id.with("help_popup");
    let is_open = Popup::is_id_open(ui.ctx(), popup_id);

    let (rect, response) = ui.allocate_exact_size(Vec2::splat(BUTTON_SIZE), Sense::click());
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(rect) {
        let hover_t = ui
            .ctx()
            .animate_bool_responsive(response.id.with("hover"), response.hovered());
        let (fill, border, icon_col) = if is_open {
            (ACCENT_SOFT, ACCENT_BORDER, ACCENT_HOVER)
        } else {
            (
                BG_CONTROL.lerp_to_gamma(BG_CONTROL_HOVER, hover_t),
                BORDER_SUBTLE.lerp_to_gamma(BORDER_HOVER, hover_t),
                TEXT_SECONDARY.lerp_to_gamma(TEXT_PRIMARY, hover_t),
            )
        };

        let radius = BUTTON_SIZE * 0.5;
        let painter = ui.painter();
        painter.circle(rect.center(), radius, fill, Stroke::new(1.0, border));
        if response.has_focus() {
            painter.circle_stroke(rect.center(), radius - 1.0, Stroke::new(1.5, BORDER_FOCUS));
        }
        paint_icon(
            painter,
            Rect::from_center_size(rect.center(), Vec2::splat(12.0)),
            Icon::Info,
            icon_col,
            1.5,
        );
    }

    let response = if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    };

    let popup_frame = Frame::NONE
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0, BORDER_HOVER))
        .corner_radius(CORNER_PANEL)
        .inner_margin(Margin::same(POPUP_PAD as i8))
        .shadow(Shadow::NONE);

    Popup::from_toggle_button_response(&response)
        .id(popup_id)
        .width(POPUP_WIDTH)
        .gap(8.0)
        .frame(popup_frame)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            let content_w = POPUP_WIDTH - POPUP_PAD * 2.0;
            ui.set_min_width(content_w);
            ui.set_max_width(content_w);
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.label(
                RichText::new(heading)
                    .font(font_medium(13.0))
                    .color(TEXT_PRIMARY),
            );
            ui.label(
                RichText::new(body)
                    .font(font_regular(12.0))
                    .color(TEXT_SECONDARY),
            );
        });

    response
}

/// Recessed rounded search input (`#121419`) with leading `Icon::Search` and trailing
/// `Icon::Close` clear button when non-empty.
pub fn search_input(ui: &mut Ui, query: &mut String, placeholder: &str, width: f32) -> Response {
    let w = width.max(120.0);
    let (rect, outer_resp) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT), Sense::hover());

    let bg_idx = ui.painter().add(Shape::Noop);

    let has_text = !query.is_empty();
    let right_inset = if has_text { 30.0 } else { 10.0 };
    let text_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 32.0, rect.top() + 3.0),
        Pos2::new(
            (rect.right() - right_inset).max(rect.left() + 40.0),
            rect.bottom() - 3.0,
        ),
    );

    let mut text_resp = ui
        .scope_builder(
            UiBuilder::new()
                .max_rect(text_rect)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                ui.add_sized(
                    text_rect.size(),
                    TextEdit::singleline(query)
                        .frame(Frame::NONE)
                        .margin(Margin::ZERO)
                        .font(font_regular(13.0))
                        .align(Align2::LEFT_CENTER)
                        .hint_text(
                            RichText::new(placeholder)
                                .font(font_regular(13.0))
                                .color(TEXT_MUTED),
                        ),
                )
            },
        )
        .inner;

    let mut cleared = false;
    if has_text {
        let clear_rect = Rect::from_center_size(
            Pos2::new(rect.right() - 15.0, rect.center().y),
            Vec2::splat(20.0),
        );
        let clear_id = text_resp.id.with("clear");
        let clear_resp = ui.interact(clear_rect, clear_id, Sense::click());
        if clear_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let hover_t = ui
            .ctx()
            .animate_bool_responsive(clear_id.with("h"), clear_resp.hovered());
        if hover_t > 0.01 {
            ui.painter().rect_filled(
                clear_rect,
                CORNER_SM,
                BG_CONTROL_HOVER.gamma_multiply(hover_t),
            );
        }
        paint_icon(
            ui.painter(),
            Rect::from_center_size(clear_rect.center(), Vec2::splat(12.5)),
            Icon::Close,
            TEXT_MUTED.lerp_to_gamma(TEXT_PRIMARY, hover_t),
            1.6,
        );
        if clear_resp.on_hover_text("Clear search").clicked() {
            query.clear();
            cleared = true;
            text_resp.mark_changed();
        }
    }

    // Paint outer shell behind the TextEdit with zero 1-frame focus lag.
    let focused = text_resp.has_focus();
    let hovered = outer_resp.hovered() || text_resp.hovered();
    let border = if focused {
        BORDER_FOCUS
    } else if hovered {
        BORDER_HOVER
    } else {
        BORDER_SUBTLE
    };
    ui.painter().set(
        bg_idx,
        Shape::Vec(vec![
            Shape::rect_filled(rect, CORNER_CONTROL, BG_INPUT),
            Shape::rect_stroke(
                rect,
                CORNER_CONTROL,
                Stroke::new(1.0, border),
                StrokeKind::Inside,
            ),
        ]),
    );

    // Leading Search vector icon.
    let icon_col = if focused { TEXT_SECONDARY } else { TEXT_MUTED };
    paint_icon(
        ui.painter(),
        Rect::from_center_size(
            Pos2::new(rect.left() + 16.0, rect.center().y),
            Vec2::splat(14.0),
        ),
        Icon::Search,
        icon_col,
        1.55,
    );

    if cleared {
        text_resp.request_focus();
    }

    text_resp
}

/// Clean rounded dark input field (`#121419`) with subtle focus border and optional monospace font.
pub fn text_field(
    ui: &mut Ui,
    value: &mut String,
    placeholder: &str,
    width: f32,
    mono: bool,
) -> Response {
    let enabled = ui.is_enabled();
    let w = width.max(72.0);
    let (rect, outer_resp) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT), Sense::hover());

    let bg_idx = ui.painter().add(Shape::Noop);
    let inner_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 10.0, rect.top() + 3.0),
        Pos2::new(
            (rect.right() - 10.0).max(rect.left() + 20.0),
            rect.bottom() - 3.0,
        ),
    );

    let font = if mono {
        font_mono(12.5)
    } else {
        font_regular(13.0)
    };

    let text_resp = ui
        .scope_builder(
            UiBuilder::new()
                .max_rect(inner_rect)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                ui.add_sized(
                    inner_rect.size(),
                    TextEdit::singleline(value)
                        .frame(Frame::NONE)
                        .margin(Margin::ZERO)
                        .font(font.clone())
                        .align(Align2::LEFT_CENTER)
                        .hint_text(RichText::new(placeholder).font(font).color(TEXT_MUTED)),
                )
            },
        )
        .inner;

    let focused = enabled && text_resp.has_focus();
    let hovered = enabled && (outer_resp.hovered() || text_resp.hovered());
    let bg = if enabled {
        BG_INPUT
    } else {
        BG_INPUT.gamma_multiply(0.65)
    };
    let border = if focused {
        BORDER_FOCUS
    } else if hovered {
        BORDER_HOVER
    } else {
        BORDER_SUBTLE
    };

    ui.painter().set(
        bg_idx,
        Shape::Vec(vec![
            Shape::rect_filled(rect, CORNER_CONTROL, bg),
            Shape::rect_stroke(
                rect,
                CORNER_CONTROL,
                Stroke::new(1.0, border),
                StrokeKind::Inside,
            ),
        ]),
    );

    text_resp
}

/// Shared implementation for [`number_field`] and [`number_field_f64`].
///
/// Keeps the in-progress text buffer in egui temporary memory keyed by `id_salt` so typing is
/// not disrupted by external value changes (e.g. a paired slider). While the field is focused the
/// raw text is preserved; every successful parse is clamped into `min..=max` and written back to
/// `value`. When focus is lost the text re-syncs from the clamped `value`, discarding invalid or
/// out-of-range input.
fn numeric_field_impl<T>(
    ui: &mut Ui,
    id_salt: impl AsIdSalt,
    value: &mut T,
    min: T,
    max: T,
    width: f32,
) -> Response
where
    T: std::str::FromStr + std::fmt::Display + Copy + PartialOrd,
{
    let id = ui.make_persistent_id(id_salt);
    let focused_id = id.with("focused");
    let was_focused = ui
        .ctx()
        .data_mut(|d| d.get_temp::<bool>(focused_id))
        .unwrap_or(false);

    let mut text = ui
        .ctx()
        .data_mut(|d| d.get_temp::<String>(id))
        .unwrap_or_else(|| value.to_string());
    if !was_focused {
        // Not editing: always mirror the authoritative value (covers slider/preset changes).
        text = value.to_string();
    }

    let resp = text_field(ui, &mut text, "", width, true);
    let focused = resp.has_focus();

    let clamp = |v: T| {
        if v < min {
            min
        } else if v > max {
            max
        } else {
            v
        }
    };
    if let Ok(parsed) = text.trim().parse::<T>() {
        *value = clamp(parsed);
    }
    if was_focused && !focused {
        // Commit on blur: drop invalid text and reflect the clamped value.
        text = value.to_string();
    }

    ui.ctx().data_mut(|d| {
        d.insert_temp(id, text);
        d.insert_temp(focused_id, focused);
    });
    resp
}

/// Compact numeric input for `u32` values, styled identically to [`text_field`] (mono font).
///
/// Typed values are parsed on every change and clamped into `range`; invalid text is discarded
/// when the field loses focus. Pair with [`sleek_slider`] for combined coarse + precise entry.
pub fn number_field(
    ui: &mut Ui,
    id_salt: impl AsIdSalt,
    value: &mut u32,
    range: RangeInclusive<u32>,
    width: f32,
) -> Response {
    numeric_field_impl(ui, id_salt, value, *range.start(), *range.end(), width)
}

/// Compact numeric input for `f64` values (e.g. target file sizes), styled like [`text_field`].
///
/// Behaves identically to [`number_field`] but parses floating-point text.
pub fn number_field_f64(
    ui: &mut Ui,
    id_salt: impl AsIdSalt,
    value: &mut f64,
    range: RangeInclusive<f64>,
    width: f32,
) -> Response {
    numeric_field_impl(ui, id_salt, value, *range.start(), *range.end(), width)
}

/// Masked secret/password input field (`#121419`) styled identically to [`text_field`],
/// with an inline `Icon::Eye` / `Icon::EyeOff` reveal toggle button.
pub fn password_field(
    ui: &mut Ui,
    value: &mut String,
    placeholder: &str,
    width: f32,
    revealed: &mut bool,
) -> Response {
    let enabled = ui.is_enabled();
    let w = width.max(96.0);
    let (rect, outer_resp) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT), Sense::hover());

    let bg_idx = ui.painter().add(Shape::Noop);
    let inner_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 10.0, rect.top() + 3.0),
        Pos2::new(
            (rect.right() - 32.0).max(rect.left() + 24.0),
            rect.bottom() - 3.0,
        ),
    );

    let font = font_mono(12.5);
    let text_resp = ui
        .scope_builder(
            UiBuilder::new()
                .max_rect(inner_rect)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                ui.add_sized(
                    inner_rect.size(),
                    TextEdit::singleline(value)
                        .password(!*revealed)
                        .frame(Frame::NONE)
                        .margin(Margin::ZERO)
                        .font(font.clone())
                        .align(Align2::LEFT_CENTER)
                        .hint_text(RichText::new(placeholder).font(font).color(TEXT_MUTED)),
                )
            },
        )
        .inner;

    let toggle_rect = Rect::from_center_size(
        Pos2::new(rect.right() - 15.0, rect.center().y),
        Vec2::splat(20.0),
    );
    let toggle_id = text_resp.id.with("reveal_toggle");
    let toggle_sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let toggle_resp = ui.interact(toggle_rect, toggle_id, toggle_sense);
    if enabled && toggle_resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let hover_t = ui
        .ctx()
        .animate_bool_responsive(toggle_id.with("h"), enabled && toggle_resp.hovered());
    if hover_t > 0.01 {
        ui.painter().rect_filled(
            toggle_rect,
            CORNER_SM,
            BG_CONTROL_HOVER.gamma_multiply(hover_t),
        );
    }

    let eye_icon = if *revealed { Icon::EyeOff } else { Icon::Eye };
    let eye_col = if !enabled {
        TEXT_MUTED.gamma_multiply(0.55)
    } else {
        TEXT_MUTED.lerp_to_gamma(TEXT_PRIMARY, hover_t)
    };
    paint_icon(
        ui.painter(),
        Rect::from_center_size(toggle_rect.center(), Vec2::splat(14.0)),
        eye_icon,
        eye_col,
        1.55,
    );

    let tooltip = if *revealed {
        "Hide secret"
    } else {
        "Reveal secret"
    };
    if enabled && toggle_resp.on_hover_text(tooltip).clicked() {
        *revealed = !*revealed;
    }

    let focused = enabled && text_resp.has_focus();
    let hovered = enabled && (outer_resp.hovered() || text_resp.hovered());
    let bg = if enabled {
        BG_INPUT
    } else {
        BG_INPUT.gamma_multiply(0.65)
    };
    let border = if focused {
        BORDER_FOCUS
    } else if hovered {
        BORDER_HOVER
    } else {
        BORDER_SUBTLE
    };

    ui.painter().set(
        bg_idx,
        Shape::Vec(vec![
            Shape::rect_filled(rect, CORNER_CONTROL, bg),
            Shape::rect_stroke(
                rect,
                CORNER_CONTROL,
                Stroke::new(1.0, border),
                StrokeKind::Inside,
            ),
        ]),
    );

    text_resp
}

/// Crisp tactile monospace keycap badge for displaying keyboard shortcuts (e.g. `F8`, `Alt+F9`).
pub fn hotkey_badge(ui: &mut Ui, text: &str) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font_mono(11.0), TEXT_PRIMARY);
    let size = Vec2::new(galley.size().x + 14.0, 22.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_SM,
            BG_CONTROL,
            Stroke::new(1.0, BORDER_HOVER),
            StrokeKind::Inside,
        );
        painter.galley(rect.center() - galley.size() * 0.5, galley, TEXT_PRIMARY);
    }

    response
}

const ACTIVE_HOTKEY_RECORDER_KEY: &str = "cliprs_active_hotkey_recorder_id";
const ACTIVE_HOTKEY_MANUAL_EDIT_KEY: &str = "cliprs_active_hotkey_manual_edit";

fn active_hotkey_recorder_key() -> Id {
    Id::unique(ACTIVE_HOTKEY_RECORDER_KEY)
}

fn active_hotkey_manual_edit_key() -> Id {
    Id::unique(ACTIVE_HOTKEY_MANUAL_EDIT_KEY)
}

/// Returns `true` when any [`hotkey_recorder`] widget in `ctx` is currently listening for a key
/// combination (or open in manual text-edit fallback), allowing global OS and application
/// shortcuts to stay cleanly suppressed while binding a new shortcut.
pub fn is_recording_hotkey(ctx: &Context) -> bool {
    ctx.data(|d| {
        d.get_temp::<Option<Id>>(active_hotkey_recorder_key())
            .flatten()
            .is_some()
            || d.get_temp::<Option<(Id, String)>>(active_hotkey_manual_edit_key())
                .flatten()
                .is_some()
    })
}

/// Cancel any active [`hotkey_recorder`] session (recording or manual edit) and surrender its
/// keyboard focus so switching views or hiding the window to the tray never leaves global or
/// editor shortcuts suppressed.
pub fn cancel_hotkey_recording(ctx: &Context) {
    let rec_key = active_hotkey_recorder_key();
    let edit_key = active_hotkey_manual_edit_key();
    let (prev_rec, prev_edit) = ctx.data_mut(|d| {
        let old_rec = d.get_temp::<Option<Id>>(rec_key).flatten();
        d.insert_temp::<Option<Id>>(rec_key, None);
        let old_edit = d
            .get_temp::<Option<(Id, String)>>(edit_key)
            .flatten()
            .map(|(id, _)| id);
        d.insert_temp::<Option<(Id, String)>>(edit_key, None);
        (old_rec, old_edit)
    });
    if let Some(id) = prev_rec {
        ctx.memory_mut(|m| m.surrender_focus(id));
    }
    if let Some(id) = prev_edit {
        ctx.memory_mut(|m| m.surrender_focus(id.with("manual_input")));
    }
}

/// Format currently held modifier keys into a live preview string while recording
/// (e.g. `"Ctrl + Shift + …"`). Returns `None` when no modifiers are held.
pub fn format_held_modifiers_preview(modifiers: Modifiers) -> Option<String> {
    let mut parts: Vec<&'static str> = Vec::with_capacity(4);
    let has_ctrl = modifiers.ctrl || (modifiers.command && !modifiers.mac_cmd);
    if has_ctrl {
        parts.push("Ctrl");
    }
    if modifiers.mac_cmd {
        parts.push("Super");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("{} + …", parts.join(" + ")))
    }
}

/// Convert an `egui` key press plus active modifiers into canonical `parse_hotkey` syntax
/// (such as `"F8"`, `"Ctrl+Shift+S"`, `"Super+Shift+S"`, `"Alt+F10"`, `"Super+Alt+5"`).
///
/// Returns `None` for control keys reserved by the recorder itself (`Escape`, `Backspace`,
/// `Delete`, `Enter`), standalone modifier keys, or keys unsupported by `global-hotkey`.
pub fn egui_key_to_hotkey_string(key: Key, modifiers: Modifiers) -> Option<String> {
    let key_name = match key {
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        Key::F13 => "F13",
        Key::F14 => "F14",
        Key::F15 => "F15",
        Key::F16 => "F16",
        Key::F17 => "F17",
        Key::F18 => "F18",
        Key::F19 => "F19",
        Key::F20 => "F20",
        Key::F21 => "F21",
        Key::F22 => "F22",
        Key::F23 => "F23",
        Key::F24 => "F24",
        Key::A => "A",
        Key::B => "B",
        Key::C => "C",
        Key::D => "D",
        Key::E => "E",
        Key::F => "F",
        Key::G => "G",
        Key::H => "H",
        Key::I => "I",
        Key::J => "J",
        Key::K => "K",
        Key::L => "L",
        Key::M => "M",
        Key::N => "N",
        Key::O => "O",
        Key::P => "P",
        Key::Q => "Q",
        Key::R => "R",
        Key::S => "S",
        Key::T => "T",
        Key::U => "U",
        Key::V => "V",
        Key::W => "W",
        Key::X => "X",
        Key::Y => "Y",
        Key::Z => "Z",
        Key::Num0 => "0",
        Key::Num1 | Key::Exclamationmark => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::Space => "Space",
        Key::Tab => "Tab",
        Key::Insert => "Insert",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        Key::ArrowUp => "Up",
        Key::ArrowDown => "Down",
        Key::ArrowLeft => "Left",
        Key::ArrowRight => "Right",
        Key::PrintScreen => "PrintScreen",
        Key::ScrollLock => "ScrollLock",
        Key::Pause => "Pause",
        Key::Minus => "-",
        Key::Equals => "=",
        Key::Plus => "NumpadAdd",
        Key::OpenBracket | Key::OpenCurlyBracket => "[",
        Key::CloseBracket | Key::CloseCurlyBracket => "]",
        Key::Backslash | Key::Pipe => "\\",
        Key::IntlBackslash => "IntlBackslash",
        Key::Semicolon | Key::Colon => ";",
        Key::Quote => "'",
        Key::Comma => ",",
        Key::Period => ".",
        Key::Slash | Key::Questionmark => "/",
        Key::Backtick => "`",
        _ => return None,
    };

    let mut parts: Vec<&'static str> = Vec::with_capacity(5);
    let has_ctrl = modifiers.ctrl || (modifiers.command && !modifiers.mac_cmd);
    if has_ctrl {
        parts.push("Ctrl");
    }
    if modifiers.mac_cmd {
        parts.push("Super");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    parts.push(key_name);

    Some(parts.join("+"))
}

fn clipboard_event_modifiers(current_mods: Modifiers) -> Modifiers {
    if !current_mods.is_none() {
        return current_mods;
    }
    if cfg!(target_os = "macos") {
        Modifiers {
            mac_cmd: true,
            command: true,
            ..Modifiers::NONE
        }
    } else {
        Modifiers {
            ctrl: true,
            command: true,
            ..Modifiers::NONE
        }
    }
}

/// Click-to-record tactile keycap widget for binding global keyboard shortcuts.
///
/// Clicking enters live recording mode (`"Press shortcut…"` with live held-modifier preview and
/// accent border), capturing physical keys + modifiers into canonical `parse_hotkey` syntax (so
/// non-US / Polish macOS `Option+Letter` layouts and `Cmd/Ctrl+C/X/V` clipboard combos record
/// reliably). `Escape` cancels recording without modifying `value`; `Backspace` or `Delete`
/// clears optional bindings (`!required`). Right-clicking enters a compact inline manual-edit
/// fallback (`Enter` to apply, `Esc` to cancel).
pub fn hotkey_recorder(
    ui: &mut Ui,
    id_salt: impl AsIdSalt,
    value: &mut String,
    required: bool,
    width: f32,
) -> Response {
    let enabled = ui.is_enabled();
    let id = ui.make_persistent_id(id_salt);
    let rec_key = active_hotkey_recorder_key();
    let edit_key = active_hotkey_manual_edit_key();

    let manual_edit_draft: Option<String> = ui.ctx().data(|d| {
        d.get_temp::<Option<(Id, String)>>(edit_key)
            .flatten()
            .and_then(|(active_id, draft)| (active_id == id).then_some(draft))
    });

    if let Some(mut draft) = manual_edit_draft {
        if !enabled {
            ui.ctx()
                .data_mut(|d| d.insert_temp::<Option<(Id, String)>>(edit_key, None));
        } else {
            return render_manual_hotkey_editor(
                ui, id, edit_key, &mut draft, value, required, width,
            );
        }
    }

    let mut is_recording = ui
        .ctx()
        .data(|d| d.get_temp::<Option<Id>>(rec_key).flatten() == Some(id));

    let w = width.max(116.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (_, raw_rect) = ui.allocate_space(Vec2::new(w, CONTROL_HEIGHT));
    let rect = Rect::from_center_size(raw_rect.center(), Vec2::new(w, CONTROL_HEIGHT));
    let mut response = ui.interact(rect, id, sense);

    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    // Right-click opens the compact inline manual-edit fallback (helpful when an OS/MacBook
    // intercepts a specific Fn/F-key chord).
    if enabled && response.secondary_clicked() {
        if is_recording {
            ui.ctx()
                .data_mut(|d| d.insert_temp::<Option<Id>>(rec_key, None));
            ui.ctx().memory_mut(|m| m.surrender_focus(id));
        }
        ui.ctx().data_mut(|d| {
            d.insert_temp::<Option<(Id, String)>>(edit_key, Some((id, value.clone())));
        });
        ui.ctx()
            .memory_mut(|m| m.request_focus(id.with("manual_input")));
        ui.ctx().request_repaint();
        return response;
    }

    let mut started_this_frame = false;
    // While actively recording, only treat a real mouse click on the pill (NOT egui's synthetic
    // Space/Enter keyboard focus click) as a toggle-off click so `Space` / `Ctrl+Shift+Space`
    // can be recorded cleanly.
    let toggle_clicked = if is_recording {
        response.clicked_by(PointerButton::Primary)
    } else {
        response.clicked()
    };

    if enabled && toggle_clicked {
        if is_recording {
            is_recording = false;
            ui.ctx()
                .data_mut(|d| d.insert_temp::<Option<Id>>(rec_key, None));
            ui.ctx().memory_mut(|m| m.surrender_focus(id));
        } else {
            is_recording = true;
            started_this_frame = true;
            ui.ctx().data_mut(|d| {
                d.insert_temp::<Option<Id>>(rec_key, Some(id));
                d.insert_temp::<Option<(Id, String)>>(edit_key, None);
            });
            ui.ctx().memory_mut(|m| m.request_focus(id));
        }
    } else if is_recording && response.clicked_elsewhere() {
        is_recording = false;
        ui.ctx()
            .data_mut(|d| d.insert_temp::<Option<Id>>(rec_key, None));
        ui.ctx().memory_mut(|m| m.surrender_focus(id));
    }

    if !enabled && is_recording {
        is_recording = false;
        ui.ctx()
            .data_mut(|d| d.insert_temp::<Option<Id>>(rec_key, None));
        ui.ctx().memory_mut(|m| m.surrender_focus(id));
    }

    if is_recording && !started_this_frame {
        ui.ctx().memory_mut(|m| {
            m.request_focus(id);
            m.set_focus_lock_filter(
                id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
        let mut stop_recording = false;
        let mut recorded_value: Option<String> = None;

        ui.ctx().input_mut(|i| {
            let current_mods = i.modifiers;
            let mut consume_index: Option<usize> = None;
            for (idx, ev) in i.events.iter().enumerate() {
                match ev {
                    Event::Key {
                        key: pressed_key,
                        physical_key,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } => {
                        let effective_key = physical_key.unwrap_or(*pressed_key);
                        if *pressed_key == Key::Escape || effective_key == Key::Escape {
                            stop_recording = true;
                            consume_index = Some(idx);
                            break;
                        }
                        if (matches!(*pressed_key, Key::Backspace | Key::Delete)
                            || matches!(effective_key, Key::Backspace | Key::Delete))
                            && !required
                            && modifiers.is_none()
                        {
                            recorded_value = Some(String::new());
                            stop_recording = true;
                            consume_index = Some(idx);
                            break;
                        }
                        if let Some(spec) = egui_key_to_hotkey_string(effective_key, *modifiers) {
                            recorded_value = Some(spec);
                            stop_recording = true;
                            consume_index = Some(idx);
                            break;
                        }
                    }
                    Event::Copy => {
                        let mods = clipboard_event_modifiers(current_mods);
                        if let Some(spec) = egui_key_to_hotkey_string(Key::C, mods) {
                            recorded_value = Some(spec);
                            stop_recording = true;
                            consume_index = Some(idx);
                            break;
                        }
                    }
                    Event::Cut => {
                        let mods = clipboard_event_modifiers(current_mods);
                        if let Some(spec) = egui_key_to_hotkey_string(Key::X, mods) {
                            recorded_value = Some(spec);
                            stop_recording = true;
                            consume_index = Some(idx);
                            break;
                        }
                    }
                    Event::Paste(_) | Event::PasteImage(_) => {
                        let mods = clipboard_event_modifiers(current_mods);
                        if let Some(spec) = egui_key_to_hotkey_string(Key::V, mods) {
                            recorded_value = Some(spec);
                            stop_recording = true;
                            consume_index = Some(idx);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(idx) = consume_index {
                i.events.remove(idx);
                // Swallow any companion `Event::Text` produced by Option+Letter (e.g. Polish `ś`).
                i.events.retain(|ev| !matches!(ev, Event::Text(_)));
            }
        });

        if let Some(new_val) = recorded_value {
            if *value != new_val {
                *value = new_val;
                response.mark_changed();
            }
        }
        if stop_recording {
            is_recording = false;
            ui.ctx()
                .data_mut(|d| d.insert_temp::<Option<Id>>(rec_key, None));
            ui.ctx().memory_mut(|m| m.surrender_focus(id));
        }
    }

    let held_mods_preview = if is_recording {
        ui.ctx().request_repaint();
        let live_mods = ui.ctx().input(|i| i.modifiers);
        format_held_modifiers_preview(live_mods)
    } else {
        None
    };

    if ui.is_rect_visible(rect) {
        let hover_t = ui
            .ctx()
            .animate_bool_responsive(id.with("hover"), enabled && response.hovered());
        let pressed = enabled && response.is_pointer_button_down_on();
        let trimmed = value.trim();

        let (bg, border) = if !enabled {
            (
                BG_INPUT.gamma_multiply(0.65),
                BORDER_SUBTLE.gamma_multiply(0.6),
            )
        } else if is_recording {
            (ACCENT_SOFT, ACCENT)
        } else if pressed {
            (BG_CONTROL_ACTIVE, BORDER_FOCUS)
        } else {
            (
                BG_CONTROL.lerp_to_gamma(BG_CONTROL_HOVER, hover_t),
                BORDER_SUBTLE.lerp_to_gamma(BORDER_HOVER, hover_t),
            )
        };

        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_CONTROL,
            bg,
            Stroke::new(if is_recording { 1.5 } else { 1.0 }, border),
            StrokeKind::Inside,
        );

        let clip = rect.shrink2(Vec2::new(8.0, 2.0));
        let cp = painter.with_clip_rect(clip);

        if is_recording {
            if let Some(mod_text) = held_mods_preview {
                let label_g = cp.layout_no_wrap(mod_text, font_mono(11.5), ACCENT_HOVER);
                let text_x = (rect.center().x - label_g.size().x * 0.5).max(clip.left());
                cp.galley(
                    Pos2::new(text_x, rect.center().y - label_g.size().y * 0.5),
                    label_g,
                    ACCENT_HOVER,
                );
            } else {
                let label_g = cp.layout_no_wrap(
                    "Press shortcut…".to_owned(),
                    font_medium(12.0),
                    ACCENT_HOVER,
                );
                let icon_w = 13.0;
                let gap = 5.0;
                let total_w = icon_w + gap + label_g.size().x;
                let start_x = (rect.center().x - total_w * 0.5).max(clip.left());
                let icon_rect = Rect::from_center_size(
                    Pos2::new(start_x + icon_w * 0.5, rect.center().y),
                    Vec2::splat(icon_w),
                );
                paint_icon(&cp, icon_rect, Icon::Keyboard, ACCENT_HOVER, 1.5);
                cp.galley(
                    Pos2::new(
                        start_x + icon_w + gap,
                        rect.center().y - label_g.size().y * 0.5,
                    ),
                    label_g,
                    ACCENT_HOVER,
                );
            }
        } else if !trimmed.is_empty() {
            let fg = if enabled { TEXT_PRIMARY } else { TEXT_MUTED };
            let cap_g = cp.layout_no_wrap(trimmed.to_owned(), font_mono(12.0), fg);
            let cap_w = (cap_g.size().x + 14.0).min(clip.width());
            let cap_rect = Rect::from_center_size(rect.center(), Vec2::new(cap_w, 22.0));
            cp.rect(
                cap_rect,
                CORNER_SM,
                BG_INPUT,
                Stroke::new(
                    1.0,
                    BORDER_SUBTLE.lerp_to_gamma(ACCENT_BORDER, hover_t * 0.4),
                ),
                StrokeKind::Inside,
            );
            let text_x = (cap_rect.center().x - cap_g.size().x * 0.5).max(cap_rect.left() + 5.0);
            cp.galley(
                Pos2::new(text_x, cap_rect.center().y - cap_g.size().y * 0.5),
                cap_g,
                fg,
            );
        } else {
            let fg = TEXT_MUTED.lerp_to_gamma(TEXT_SECONDARY, hover_t);
            let g = cp.layout_no_wrap("Not set".to_owned(), font_regular(12.0), fg);
            cp.galley(rect.center() - g.size() * 0.5, g, fg);
        }
    }

    let tooltip = if is_recording {
        if required {
            "Press a key combination (Esc to cancel, right-click to type manually)"
        } else {
            "Press a key combination (Esc to cancel, Backspace to clear, right-click to type manually)"
        }
    } else if required {
        "Click to record a new keyboard shortcut (right-click to type manually)"
    } else {
        "Click to record a shortcut (Backspace to clear while recording, right-click to type manually)"
    };
    response.on_hover_text(tooltip)
}

fn render_manual_hotkey_editor(
    ui: &mut Ui,
    id: Id,
    edit_key: Id,
    draft: &mut String,
    value: &mut String,
    required: bool,
    width: f32,
) -> Response {
    let w = width.max(116.0);
    let (_, raw_rect) = ui.allocate_space(Vec2::new(w, CONTROL_HEIGHT));
    let rect = Rect::from_center_size(raw_rect.center(), Vec2::new(w, CONTROL_HEIGHT));
    let input_id = id.with("manual_input");
    // Return a dedicated outer Response so intermediate `TextEdit` keystrokes on `draft` never
    // set `changed() == true` (which would trigger live `ApplyHotkeys` / un-suspend mid-typing).
    let mut response = ui.interact(rect, id, Sense::hover());

    ui.painter().rect(
        rect,
        CORNER_CONTROL,
        BG_INPUT,
        Stroke::new(1.5, ACCENT),
        StrokeKind::Inside,
    );

    // Sample Enter / Escape BEFORE `TextEdit` processes events so `TextEdit` consuming Escape
    // cannot accidentally fall through into `lost_focus()` commit.
    let (enter_pressed, esc_pressed) = ui
        .ctx()
        .input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));

    let inner = rect.shrink2(Vec2::new(8.0, 5.0));
    let text_resp = ui
        .scope_builder(
            UiBuilder::new()
                .max_rect(inner)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                ui.add(
                    TextEdit::singleline(draft)
                        .id(input_id)
                        .frame(Frame::NONE)
                        .font(font_mono(12.0))
                        .text_color(TEXT_PRIMARY)
                        .hint_text(
                            RichText::new("e.g. Ctrl+Shift+S")
                                .font(font_mono(11.0))
                                .color(TEXT_MUTED),
                        )
                        .desired_width(inner.width().max(60.0)),
                )
            },
        )
        .inner;

    let mut close_editor = false;
    let mut commit = false;
    if esc_pressed {
        close_editor = true;
    } else if enter_pressed || text_resp.lost_focus() {
        commit = true;
        close_editor = true;
    }

    if commit {
        let trimmed = draft.trim();
        if trimmed.is_empty() {
            if !required && !value.is_empty() {
                value.clear();
                response.mark_changed();
            }
        } else if let Ok(canon) = canonicalize_hotkey(trimmed) {
            if *value != canon {
                *value = canon;
                response.mark_changed();
            }
        }
    }

    if close_editor {
        ui.ctx()
            .data_mut(|d| d.insert_temp::<Option<(Id, String)>>(edit_key, None));
        ui.ctx().memory_mut(|m| m.surrender_focus(input_id));
    } else {
        ui.ctx().data_mut(|d| {
            d.insert_temp::<Option<(Id, String)>>(edit_key, Some((id, draft.clone())))
        });
    }

    response
        .on_hover_text("Type a shortcut (e.g. Ctrl+Shift+S or F8), Enter to apply, Esc to cancel")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::parse_hotkey;

    #[test]
    fn converts_egui_keys_and_modifiers_to_valid_hotkey_strings() {
        let none = Modifiers::NONE;
        assert_eq!(
            egui_key_to_hotkey_string(Key::F8, none).as_deref(),
            Some("F8")
        );
        assert_eq!(
            egui_key_to_hotkey_string(Key::F12, none).as_deref(),
            Some("F12")
        );
        assert_eq!(
            egui_key_to_hotkey_string(Key::F24, none).as_deref(),
            Some("F24")
        );

        let ctrl_shift = Modifiers {
            ctrl: true,
            shift: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            egui_key_to_hotkey_string(Key::S, ctrl_shift).as_deref(),
            Some("Ctrl+Shift+S")
        );

        let alt = Modifiers {
            alt: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            egui_key_to_hotkey_string(Key::F10, alt).as_deref(),
            Some("Alt+F10")
        );
        assert_eq!(
            egui_key_to_hotkey_string(Key::M, alt).as_deref(),
            Some("Alt+M")
        );

        let super_alt = Modifiers {
            alt: true,
            mac_cmd: true,
            command: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            egui_key_to_hotkey_string(Key::Num5, super_alt).as_deref(),
            Some("Super+Alt+5")
        );

        let cmd_shift = Modifiers {
            mac_cmd: true,
            command: true,
            shift: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            egui_key_to_hotkey_string(Key::S, cmd_shift).as_deref(),
            Some("Super+Shift+S")
        );

        // Live held modifier previews match canonical order.
        assert_eq!(format_held_modifiers_preview(Modifiers::NONE), None);
        assert_eq!(
            format_held_modifiers_preview(ctrl_shift).as_deref(),
            Some("Ctrl + Shift + …")
        );
        assert_eq!(
            format_held_modifiers_preview(cmd_shift).as_deref(),
            Some("Super + Shift + …")
        );
        assert_eq!(
            format_held_modifiers_preview(alt).as_deref(),
            Some("Alt + …")
        );

        // Special navigation and whitespace keys
        assert_eq!(
            egui_key_to_hotkey_string(Key::Space, ctrl_shift).as_deref(),
            Some("Ctrl+Shift+Space")
        );
        assert_eq!(
            egui_key_to_hotkey_string(Key::PageUp, alt).as_deref(),
            Some("Alt+PageUp")
        );
        assert_eq!(
            egui_key_to_hotkey_string(Key::ArrowLeft, alt).as_deref(),
            Some("Alt+Left")
        );

        // Control and standalone modifier keys reserved by recorder return None
        assert_eq!(egui_key_to_hotkey_string(Key::Escape, none), None);
        assert_eq!(egui_key_to_hotkey_string(Key::Backspace, none), None);
        assert_eq!(egui_key_to_hotkey_string(Key::Delete, none), None);
        assert_eq!(egui_key_to_hotkey_string(Key::Enter, none), None);
        assert_eq!(
            egui_key_to_hotkey_string(Key::ControlLeft, ctrl_shift),
            None
        );
        assert_eq!(egui_key_to_hotkey_string(Key::ShiftLeft, ctrl_shift), None);
        assert_eq!(egui_key_to_hotkey_string(Key::AltLeft, alt), None);
        assert_eq!(egui_key_to_hotkey_string(Key::SuperLeft, cmd_shift), None);

        // Every generated shortcut parses cleanly through `crate::hotkey::parse_hotkey`.
        for (k, m) in [
            (Key::F8, none),
            (Key::S, ctrl_shift),
            (Key::S, cmd_shift),
            (Key::F10, alt),
            (Key::Num5, super_alt),
            (Key::Insert, alt),
            (Key::Home, ctrl_shift),
            (Key::End, alt),
            (Key::PageDown, alt),
            (Key::Tab, ctrl_shift),
            (Key::ArrowUp, alt),
            (Key::PrintScreen, none),
            (Key::Plus, ctrl_shift),
        ] {
            let spec = egui_key_to_hotkey_string(k, m).expect("valid hotkey");
            parse_hotkey(&spec).unwrap_or_else(|e| panic!("parse_hotkey({spec:?}) failed: {e}"));
        }
    }

    #[test]
    fn cancel_hotkey_recording_clears_active_state_and_focus() {
        let ctx = Context::default();
        let rec_id = Id::unique("test_recorder_slot");
        ctx.data_mut(|d| d.insert_temp::<Option<Id>>(active_hotkey_recorder_key(), Some(rec_id)));
        ctx.memory_mut(|m| m.request_focus(rec_id));

        assert!(is_recording_hotkey(&ctx));
        cancel_hotkey_recording(&ctx);
        assert!(!is_recording_hotkey(&ctx));
        assert!(!ctx.memory(|m| m.has_focus(rec_id)));
    }

    #[test]
    fn hotkey_recorder_end_to_end_records_physical_keys_clipboard_combos_and_cancels() {
        use crate::ui::theme::apply_cliprs_theme;

        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        let mut shortcut = "Alt+F10".to_string();

        let run_frame = |ctx: &Context,
                         shortcut: &mut String,
                         required: bool,
                         mut events: Vec<Event>,
                         modifiers: Modifiers|
         -> (Rect, bool, egui::FullOutput) {
            events.insert(0, Event::ModifiersChanged(modifiers));
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 120.0))),
                events,
                ..Default::default()
            };
            let mut rect = Rect::NOTHING;
            let mut changed = false;
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let resp = hotkey_recorder(ui, "e2e_save_clip", shortcut, required, 160.0);
                    rect = resp.rect;
                    changed = resp.changed();
                });
            });
            output.textures_delta.clear();
            (rect, changed, output)
        };

        let click_pill = |ctx: &Context, shortcut: &mut String, required: bool, center: Pos2| {
            let (_, _, _) = run_frame(
                ctx,
                shortcut,
                required,
                vec![
                    Event::PointerMoved(center),
                    Event::PointerButton {
                        pos: center,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                ],
                Modifiers::NONE,
            );
            let (_, _, _) = run_frame(
                ctx,
                shortcut,
                required,
                vec![Event::PointerButton {
                    pos: center,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }],
                Modifiers::NONE,
            );
        };

        // Initial layout pass to measure pill position.
        let (pill_rect, changed, _) = run_frame(&ctx, &mut shortcut, true, vec![], Modifiers::NONE);
        assert!(!changed);
        assert!(!is_recording_hotkey(&ctx));

        // 0. Press and hold Key::K BEFORE clicking the pill so `egui` tracks it in `keys_down`
        //    and marks subsequent OS key-down events for Key::K as `repeat: true`.
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Key {
                key: Key::K,
                physical_key: Some(Key::K),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert!(!changed);

        // 1. Click pill -> enters recording mode.
        click_pill(&ctx, &mut shortcut, true, pill_rect.center());
        assert!(
            is_recording_hotkey(&ctx),
            "clicking hotkey_recorder pill must enter recording mode"
        );

        // 2. Hold Ctrl+Shift modifiers -> stays recording and renders live preview.
        let ctrl_shift = Modifiers {
            ctrl: true,
            shift: true,
            ..Modifiers::NONE
        };
        let (_, changed, out) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Key {
                key: Key::ControlLeft,
                physical_key: Some(Key::ControlLeft),
                pressed: true,
                repeat: false,
                modifiers: ctrl_shift,
            }],
            ctrl_shift,
        );
        assert!(!changed);
        assert!(
            is_recording_hotkey(&ctx),
            "holding modifiers alone must remain in recording mode"
        );
        let rendered_live_preview = out.shapes.iter().any(|clipped| {
            matches!(
                &clipped.shape,
                Shape::Text(ts) if ts.galley.text() == "Ctrl + Shift + …"
            )
        });
        assert!(
            rendered_live_preview,
            "holding Ctrl+Shift while recording must render live 'Ctrl + Shift + …' preview"
        );

        // 2b. Held auto-repeat key events (`repeat: true`, synthesized by egui because Key::K is
        //     already in `keys_down`) must be ignored while recording!
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Key {
                key: Key::K,
                physical_key: Some(Key::K),
                pressed: true,
                repeat: true,
                modifiers: ctrl_shift,
            }],
            ctrl_shift,
        );
        assert!(
            !changed,
            "auto-repeat key press must not commit while recording"
        );
        assert_eq!(shortcut, "Alt+F10");
        assert!(
            is_recording_hotkey(&ctx),
            "recorder must remain active after ignoring auto-repeat key event"
        );
        // Release Key::K before continuing.
        let (_, _, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Key {
                key: Key::K,
                physical_key: Some(Key::K),
                pressed: false,
                repeat: false,
                modifiers: ctrl_shift,
            }],
            ctrl_shift,
        );

        // 3. Press Ctrl+Shift+S -> captures "Ctrl+Shift+S", exits recording, marks changed.
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Key {
                key: Key::S,
                physical_key: Some(Key::S),
                pressed: true,
                repeat: false,
                modifiers: ctrl_shift,
            }],
            ctrl_shift,
        );
        assert!(changed);
        assert_eq!(shortcut, "Ctrl+Shift+S");
        assert!(!is_recording_hotkey(&ctx));

        // 4. Polish macOS layout: Option+S sends non-letter logical key + physical_key: Some(Key::S)
        //    plus Event::Text("ś") -> must capture "Alt+S" cleanly!
        click_pill(&ctx, &mut shortcut, true, pill_rect.center());
        assert!(is_recording_hotkey(&ctx));
        let alt_mod = Modifiers {
            alt: true,
            ..Modifiers::NONE
        };
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![
                Event::Key {
                    key: Key::Plus,
                    physical_key: Some(Key::S),
                    pressed: true,
                    repeat: false,
                    modifiers: alt_mod,
                },
                Event::Text("ś".to_string()),
            ],
            alt_mod,
        );
        assert!(changed);
        assert_eq!(shortcut, "Alt+S");
        assert!(!is_recording_hotkey(&ctx));

        // 5. Event::Copy, Cut, and Paste with mac_cmd -> capture "Super+C", "Super+X", "Super+V"!
        click_pill(&ctx, &mut shortcut, true, pill_rect.center());
        assert!(is_recording_hotkey(&ctx));
        let mac_cmd_mod = Modifiers {
            mac_cmd: true,
            command: true,
            ..Modifiers::NONE
        };
        let (_, changed, _) = run_frame(&ctx, &mut shortcut, true, vec![Event::Copy], mac_cmd_mod);
        assert!(changed);
        assert_eq!(shortcut, "Super+C");
        assert!(!is_recording_hotkey(&ctx));

        click_pill(&ctx, &mut shortcut, true, pill_rect.center());
        let (_, changed, _) = run_frame(&ctx, &mut shortcut, true, vec![Event::Cut], mac_cmd_mod);
        assert!(changed);
        assert_eq!(shortcut, "Super+X");
        assert!(!is_recording_hotkey(&ctx));

        click_pill(&ctx, &mut shortcut, true, pill_rect.center());
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Paste("ignored".to_string())],
            mac_cmd_mod,
        );
        assert!(changed);
        assert_eq!(shortcut, "Super+V");
        assert!(!is_recording_hotkey(&ctx));

        // 5b. Ctrl+Shift+Space while focused must record "Ctrl+Shift+Space" (never fake-click cancel).
        click_pill(&ctx, &mut shortcut, true, pill_rect.center());
        assert!(is_recording_hotkey(&ctx));
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Key {
                key: Key::Space,
                physical_key: Some(Key::Space),
                pressed: true,
                repeat: false,
                modifiers: ctrl_shift,
            }],
            ctrl_shift,
        );
        assert!(changed);
        assert_eq!(shortcut, "Ctrl+Shift+Space");
        assert!(!is_recording_hotkey(&ctx));

        // 6. Escape cancels recording without modifying shortcut.
        click_pill(&ctx, &mut shortcut, true, pill_rect.center());
        assert!(is_recording_hotkey(&ctx));
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Key {
                key: Key::Escape,
                physical_key: Some(Key::Escape),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert!(!changed);
        assert_eq!(shortcut, "Ctrl+Shift+Space");
        assert!(!is_recording_hotkey(&ctx));

        // 7. Backspace on an optional binding clears it cleanly.
        click_pill(&ctx, &mut shortcut, false, pill_rect.center());
        assert!(is_recording_hotkey(&ctx));
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            false,
            vec![Event::Key {
                key: Key::Backspace,
                physical_key: Some(Key::Backspace),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert!(changed);
        assert!(shortcut.is_empty());
        assert!(!is_recording_hotkey(&ctx));

        // 8. Right-click manual edit mode: typing intermediate characters must NOT set
        //    `changed() == true` (so live apply / resume never fires mid-typing); committing with
        //    Enter canonicalizes and sets `changed() == true`; Escape cancels without modifying.
        shortcut = "Alt+F10".to_string();
        let right_click_pill = |ctx: &Context, shortcut: &mut String, center: Pos2| {
            let (_, _, _) = run_frame(
                ctx,
                shortcut,
                true,
                vec![
                    Event::PointerMoved(center),
                    Event::PointerButton {
                        pos: center,
                        button: PointerButton::Secondary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                ],
                Modifiers::NONE,
            );
            let (_, changed, _) = run_frame(
                ctx,
                shortcut,
                true,
                vec![Event::PointerButton {
                    pos: center,
                    button: PointerButton::Secondary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }],
                Modifiers::NONE,
            );
            assert!(!changed);
        };

        right_click_pill(&ctx, &mut shortcut, pill_rect.center());
        assert!(
            is_recording_hotkey(&ctx),
            "right-click manual edit must keep global hotkeys suspended"
        );
        // First frame mounts the TextEdit with focus.
        let (_, changed, _) = run_frame(&ctx, &mut shortcut, true, vec![], Modifiers::NONE);
        assert!(!changed);
        assert!(is_recording_hotkey(&ctx));

        // Clear existing draft via select-all + type "cmd+alt+k" character-by-character;
        // NONE of these intermediate edits may report `changed() == true`.
        let select_all_mod = Modifiers {
            command: true,
            ctrl: true,
            ..Modifiers::NONE
        };
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Key {
                key: Key::A,
                physical_key: Some(Key::A),
                pressed: true,
                repeat: false,
                modifiers: select_all_mod,
            }],
            select_all_mod,
        );
        assert!(!changed);
        assert_eq!(shortcut, "Alt+F10");

        for ch in ["c", "m", "d", "+", "a", "l", "t", "+", "k"] {
            let (_, changed, _) = run_frame(
                &ctx,
                &mut shortcut,
                true,
                vec![Event::Text(ch.to_string())],
                Modifiers::NONE,
            );
            assert!(
                !changed,
                "intermediate manual edit keystroke {ch:?} must NOT mark hotkey_recorder changed"
            );
            assert_eq!(
                shortcut, "Alt+F10",
                "bound shortcut must not mutate before commit"
            );
            assert!(
                is_recording_hotkey(&ctx),
                "manual edit must remain active during typing"
            );
        }

        // Pressing Enter commits canonical "Super+Alt+K", marks changed, and exits manual edit.
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Key {
                key: Key::Enter,
                physical_key: Some(Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert!(changed, "Enter in manual edit must mark changed");
        assert_eq!(shortcut, "Super+Alt+K");
        assert!(!is_recording_hotkey(&ctx));

        // Re-open manual edit, type garbage, press Escape -> cancels without changing shortcut.
        right_click_pill(&ctx, &mut shortcut, pill_rect.center());
        let (_, _, _) = run_frame(&ctx, &mut shortcut, true, vec![], Modifiers::NONE);
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Text("F9".to_string())],
            Modifiers::NONE,
        );
        assert!(!changed);
        let (_, changed, _) = run_frame(
            &ctx,
            &mut shortcut,
            true,
            vec![Event::Key {
                key: Key::Escape,
                physical_key: Some(Key::Escape),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert!(!changed, "Escape in manual edit must not commit");
        assert_eq!(shortcut, "Super+Alt+K");
        assert!(!is_recording_hotkey(&ctx));
    }

    #[test]
    fn number_field_commits_clamped_typed_values_and_resyncs_on_blur() {
        use crate::ui::theme::apply_cliprs_theme;

        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        let mut value = 30u32;
        let run_frame = |ctx: &Context, value: &mut u32, events: Vec<Event>| -> Rect {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 120.0))),
                events,
                ..Default::default()
            };
            let mut rect = Rect::NOTHING;
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let resp = number_field(ui, "test_number_field", value, 5..=300, 72.0);
                    rect = resp.rect;
                });
            });
            output.textures_delta.clear();
            rect
        };

        // Initial render mirrors the authoritative value without changing it.
        let rect = run_frame(&ctx, &mut value, Vec::new());
        assert!(rect.is_positive());
        assert_eq!(value, 30);

        // Click to focus, select all, and type a new in-range value.
        let center = rect.center();
        let click = |ctx: &Context, value: &mut u32, pressed: bool| {
            run_frame(
                ctx,
                value,
                vec![
                    Event::PointerMoved(center),
                    Event::PointerButton {
                        pos: center,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
            )
        };
        click(&ctx, &mut value, true);
        click(&ctx, &mut value, false);

        // Clear the field deterministically: move cursor to end, then Backspace per char.
        let clear_field = |ctx: &Context, value: &mut u32, chars: usize| {
            let key_event = |key: Key| Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            };
            let _ = run_frame(ctx, value, vec![key_event(Key::End)]);
            for _ in 0..chars {
                let _ = run_frame(ctx, value, vec![key_event(Key::Backspace)]);
            }
        };
        clear_field(&ctx, &mut value, 2); // clears "30"
        let _ = run_frame(&ctx, &mut value, vec![Event::Text("45".to_string())]);
        assert_eq!(value, 45, "typing a valid value must commit it");

        // Out-of-range input is clamped into the valid range.
        clear_field(&ctx, &mut value, 2); // clears "45"
        let _ = run_frame(&ctx, &mut value, vec![Event::Text("999".to_string())]);
        assert_eq!(value, 300, "values above the max must clamp");

        // Blur by clicking far away: text re-syncs from the clamped value.
        let _ = run_frame(
            &ctx,
            &mut value,
            vec![
                Event::PointerMoved(Pos2::new(350.0, 100.0)),
                Event::PointerButton {
                    pos: Pos2::new(350.0, 100.0),
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        assert_eq!(value, 300);

        // External value changes (e.g. a paired slider) are reflected when not focused.
        value = 120;
        let _ = run_frame(&ctx, &mut value, Vec::new());
        assert_eq!(value, 120);
    }
}
