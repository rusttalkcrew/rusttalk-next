//! Pieces of long, sectioned pages like Settings: section titles the sidebar can
//! jump to, label-and-control rows, a toggle, tabs, info banners, an unsaved-changes
//! bar and a danger zone.

use eframe::egui::{
    self, Align, Color32, CursorIcon, FontId, Frame, Id, Label, Layout, Margin, Rect, Response,
    RichText, Sense, Shape, Stroke, Ui, UiBuilder, Vec2, WidgetInfo, accesskit::Role,
    layers::ShapeIdx,
};

use super::{
    CONTROL_HEIGHT, HOVER_SECONDS, ON_FILL, RADIUS, RADIUS_ROW, SPACE_L, SPACE_M, SPACE_S,
    SPACE_XL, SPACE_XS, STATE_SECONDS, TEXT_BODY, TEXT_SMALL, accent, badge, bold, bold_family,
    colors, focus_ring, primary, secondary, small_close,
};

/// Section titles in a page: bigger than pane titles, smaller than page headings.
pub const TEXT_SECTION: f32 = 19.0;
/// Height of a section link under the open page in a sidebar.
const SUB_ROW: f32 = 28.0;
/// Where the guide line of section links sits, under the page icon.
const GUIDE_X: f32 = 19.0;
/// Where section link text starts, in line with the page labels.
const SUB_TEXT_X: f32 = 34.0;
const TOGGLE: Vec2 = Vec2::new(40.0, 22.0);
/// The size of `small_close`.
const CLOSE: f32 = 22.0;
/// Room above and below the content of a `setting_row`.
const ROW_PAD: f32 = SPACE_XS;
/// Narrower settings rows put the control under the text, so neither gets squeezed.
const STACK_WIDTH: f32 = 440.0;

/// The sections of the page being drawn, collected while a sectioned page draws.
#[derive(Clone, Default)]
pub struct Sections {
    pub titles: Vec<String>,
    /// The top of each section on screen, divider included.
    pub tops: Vec<f32>,
    /// The section to scroll to while drawing.
    pub jump: Option<usize>,
}

/// How long a found setting stays lit (#856).
const FOUND_SECONDS: f64 = 2.0;
/// How long a setting is looked for before giving up, as when it isn't on the page.
const FIND_SECONDS: f64 = 2.0;

/// A setting asked for by `show_setting`.
#[derive(Clone)]
struct Wanted {
    label: String,
    asked: f64,
    /// When its row was first drawn.
    seen: Option<f64>,
}

fn wanted_id() -> Id {
    Id::unique("rusttalk wanted setting")
}

/// Scroll to the setting called `label` (a `setting_row` or a `page_section`) when it
/// is drawn next, and light it up for a moment: what the quick switcher picked (#856).
pub fn show_setting(ctx: &egui::Context, label: &str) {
    let now = ctx.input(|input| input.time);
    let wanted = Wanted {
        label: label.to_owned(),
        asked: now,
        seen: None,
    };
    ctx.data_mut(|data| data.insert_temp(wanted_id(), wanted));
    ctx.request_repaint();
}

/// Where a setting was drawn, behind `background`: scrolls there and lights it up when it
/// is the one asked for.
fn spot(ui: &Ui, label: &str, help: &str, rect: Rect, background: ShapeIdx) {
    #[cfg(test)]
    ui.data_mut(|data| {
        let seen = data.get_temp_mut_or_default::<Vec<(String, String)>>(drawn_id());
        seen.push((label.to_owned(), help.to_owned()));
    });
    #[cfg(not(test))]
    let _ = help;
    let Some(mut wanted) = ui.data(|data| data.get_temp::<Wanted>(wanted_id())) else {
        return;
    };
    let now = ui.input(|input| input.time);
    let forget = |ui: &Ui| ui.data_mut(|data| data.remove::<Wanted>(wanted_id()));
    if wanted.label != label {
        if wanted.seen.is_none() && now - wanted.asked > FIND_SECONDS {
            forget(ui);
        }
        return;
    }
    let seen = *wanted.seen.get_or_insert(now);
    let age = now - seen;
    if age >= FOUND_SECONDS {
        forget(ui);
        return;
    }
    // A little while, not once: the page may still settle its row sizes.
    if age < 0.3 {
        ui.scroll_to_rect(rect.expand(SPACE_L), Some(Align::Center));
    }
    let fade = 1.0 - (age / FOUND_SECONDS) as f32;
    let fade = fade * fade;
    let accent = accent(ui).base;
    let rect = rect.expand(SPACE_XS);
    let light = Shape::Vec(vec![
        Shape::rect_filled(rect, RADIUS, accent.gamma_multiply(0.16 * fade)),
        Shape::rect_stroke(
            rect,
            RADIUS,
            Stroke::new(2.0, accent.gamma_multiply(fade)),
            egui::StrokeKind::Inside,
        ),
    ]);
    ui.painter().set(background, light);
    ui.data_mut(|data| data.insert_temp(wanted_id(), wanted));
    ui.ctx().request_repaint();
}

#[cfg(test)]
fn drawn_id() -> Id {
    Id::unique("rusttalk drawn settings")
}

/// The settings (label, help) drawn since the last call, for tests that check every
/// setting can be found.
#[cfg(test)]
pub fn drawn_settings(ctx: &egui::Context) -> Vec<(String, String)> {
    ctx.data_mut(|data| data.remove_temp(drawn_id()))
        .unwrap_or_default()
}

fn sections_id() -> Id {
    Id::unique("rusttalk page sections")
}

/// Collect the sections `add` draws with `page_section`, scrolling to `jump`.
pub fn collect_sections<R>(
    ui: &mut Ui,
    jump: Option<usize>,
    add: impl FnOnce(&mut Ui) -> R,
) -> (R, Sections) {
    let collecting = Sections {
        jump,
        ..Sections::default()
    };
    ui.data_mut(|data| data.insert_temp(sections_id(), collecting));
    let inner = add(ui);
    let sections = ui
        .data_mut(|data| data.remove_temp(sections_id()))
        .unwrap_or_default();
    (inner, sections)
}

/// A large section title with a divider above it, except for a page's first section.
/// In a page drawn through `collect_sections` the sidebar lists it and can scroll here.
pub fn page_section(ui: &mut Ui, title: &str) -> Response {
    let mut sections: Option<Sections> = ui.data(|data| data.get_temp(sections_id()));
    let first = sections.as_ref().map_or_else(
        || ui.cursor().top() <= ui.max_rect().top() + 1.0,
        |s| s.titles.is_empty(),
    );
    let top = ui.cursor().top();
    if first {
        ui.add_space(SPACE_S);
    } else {
        ui.add_space(SPACE_XL);
        let y = ui.cursor().top();
        let x = ui.max_rect().x_range();
        ui.painter()
            .hline(x, y, Stroke::new(1.0, colors(ui).border));
        ui.add_space(SPACE_XL);
    }
    let text = RichText::new(title)
        .family(bold_family())
        .size(TEXT_SECTION)
        .color(colors(ui).strong);
    let background = ui.painter().add(Shape::Noop);
    let response = ui.add(Label::new(text).selectable(false));
    spot(ui, title, "", response.rect, background);
    ui.add_space(SPACE_S);
    if let Some(s) = &mut sections {
        if s.jump == Some(s.titles.len()) {
            ui.scroll_to_rect(response.rect.expand(SPACE_L), Some(Align::TOP));
        }
        s.titles.push(title.to_owned());
        s.tops.push(top);
        ui.data_mut(|data| data.insert_temp(sections_id(), s.clone()));
    }
    response
}

/// The section `view_top` is in: the last one whose top passed it, or the last one when
/// scrolled to the end, so short last sections can be reached.
pub fn current_section(tops: &[f32], view_top: f32, at_end: bool) -> usize {
    if at_end {
        return tops.len().saturating_sub(1);
    }
    tops.iter()
        .rposition(|top| *top <= view_top + SPACE_XL)
        .unwrap_or(0)
}

/// A settings row: `label` with a line of `help` on the left, `control` on the right.
/// Sizes come from the last frame, so a size change redraws the frame unseen.
pub fn setting_row<R>(
    ui: &mut Ui,
    label: &str,
    help: &str,
    control: impl FnOnce(&mut Ui) -> R,
) -> R {
    tagged_row(ui, label, None, help, control)
}

/// A `setting_row` with a red `tag` after the label, for settings that need care.
pub fn tagged_row<R>(
    ui: &mut Ui,
    label: &str,
    tag: Option<&str>,
    help: &str,
    control: impl FnOnce(&mut Ui) -> R,
) -> R {
    let width = ui.available_width();
    let id = ui.scope_id().with(("setting row", label));
    let (control_size, text_height): (Vec2, f32) =
        ui.data(|data| data.get_temp(id)).unwrap_or_default();
    let background = ui.painter().add(Shape::Noop);
    // Also when the control would leave the text less than its share.
    if width < STACK_WIDTH || control_size.x + SPACE_L > width * 0.6 {
        let top = ui.cursor().min;
        let inner = stacked_row(ui, id, label, tag, help, control);
        let rect = Rect::from_min_max(top, egui::pos2(top.x + width, ui.cursor().min.y));
        spot(ui, label, help, rect, background);
        return inner;
    }
    let height = control_size.y.max(text_height).max(CONTROL_HEIGHT);
    let min = ui.cursor().min + Vec2::new(0.0, ROW_PAD);
    let text_width = (width - control_size.x - SPACE_L).max(width * 0.4);

    let text_top = min.y + (height - text_height) / 2.0;
    let mut text = ui.new_child(
        UiBuilder::new()
            .max_rect(Rect::from_min_size(
                egui::pos2(min.x, text_top),
                Vec2::new(text_width, height),
            ))
            .layout(Layout::top_down(Align::Min)),
    );
    row_text(&mut text, label, tag, help);
    let new_text = text.min_rect().height();

    let control_top = min.y + (height - control_size.y) / 2.0;
    let mut controls = ui.new_child(
        UiBuilder::new()
            .max_rect(Rect::from_min_max(
                // Until measured, the control gets all the room the text leaves.
                egui::pos2(
                    if control_size.x > 0.0 {
                        min.x + width - control_size.x
                    } else {
                        min.x + width * 0.4 + SPACE_L
                    },
                    control_top,
                ),
                egui::pos2(
                    min.x + width,
                    control_top + control_size.y.max(CONTROL_HEIGHT),
                ),
            ))
            .layout(Layout::left_to_right(Align::Center)),
    );
    let inner = control(&mut controls);
    let new_control = if controls.min_rect().width() > 0.5 {
        controls.min_rect().size()
    } else {
        Vec2::ZERO
    };

    let changed =
        (new_control - control_size).length() > 0.5 || (new_text - text_height).abs() > 0.5;
    if changed {
        ui.data_mut(|data| data.insert_temp(id, (new_control, new_text)));
        ui.ctx().request_discard("settings row size");
    }
    let height = new_control.y.max(new_text).max(CONTROL_HEIGHT);
    let row = Rect::from_min_size(
        min - Vec2::new(0.0, ROW_PAD),
        Vec2::new(width, height + 2.0 * ROW_PAD),
    );
    ui.allocate_rect(row, Sense::hover());
    spot(ui, label, help, row, background);
    inner
}

/// The label (with its tag) and help of a settings row.
fn row_text(ui: &mut Ui, label: &str, tag: Option<&str>, help: &str) {
    ui.spacing_mut().item_spacing.y = 2.0;
    ui.horizontal_wrapped(|ui| {
        ui.add(Label::new(bold(label).color(colors(ui).strong)).wrap());
        if let Some(tag) = tag {
            badge(ui, tag, colors(ui).danger);
        }
    });
    if !help.is_empty() {
        let help = RichText::new(help).size(TEXT_SMALL).color(colors(ui).muted);
        ui.add(Label::new(help).wrap());
    }
}

/// A settings row too narrow for the control beside the text: the control goes under it.
fn stacked_row<R>(
    ui: &mut Ui,
    id: Id,
    label: &str,
    tag: Option<&str>,
    help: &str,
    control: impl FnOnce(&mut Ui) -> R,
) -> R {
    ui.vertical(|ui| {
        ui.add_space(ROW_PAD);
        ui.scope(|ui| row_text(ui, label, tag, help));
        ui.add_space(SPACE_XS);
        let shown = ui.horizontal(control);
        // Measured here too, so a row goes back beside its text when there is room.
        let size = shown.response.rect.size();
        ui.data_mut(|data| data.insert_temp(id, (size, 0.0_f32)));
        ui.add_space(ROW_PAD);
        shown.inner
    })
    .inner
}

/// A `setting_row` with a toggle.
pub fn toggle_row(ui: &mut Ui, on: &mut bool, label: &str, help: &str) -> Response {
    setting_row(ui, label, help, |ui| toggle(ui, on, label))
}

/// An on/off switch that slides and fills with the accent; `label` is its accessible name.
pub fn toggle(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    let (rect, mut response) = ui.allocate_exact_size(TOGGLE, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let value = *on;
    response.widget_info(|| WidgetInfo::selected(Role::Switch, ui.is_enabled(), value, label));
    let c = colors(ui);
    let t = ui
        .ctx()
        .animate_bool_with_time(response.id.with("on"), value, STATE_SECONDS);
    let hover = ui.ctx().animate_bool_with_time(
        response.id.with("hover"),
        response.hovered(),
        HOVER_SECONDS,
    );
    let off = c.offline.lerp_to_gamma(c.muted, 0.5 * hover);
    let fill = off.lerp_to_gamma(accent(ui).base, t);
    let radius = rect.height() / 2.0;
    let painter = ui.painter();
    painter.rect_filled(rect, radius, fill);
    let knob = egui::pos2(
        egui::lerp(rect.left() + radius..=rect.right() - radius, t),
        rect.center().y,
    );
    painter.circle_filled(knob, radius - 3.0, ON_FILL);
    focus_ring(ui, &response, radius as u8);
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// Short tabs side by side as pills, the open one filled, as wide as their words
/// (not across the row), for a header; they wrap when the row is too narrow.
/// Returns whether the open tab changed.
pub fn pill_tabs<T: Copy + PartialEq>(ui: &mut Ui, value: &mut T, choices: &[(T, &str)]) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::splat(SPACE_XS);
        for (choice, label) in choices {
            let on = *value == *choice;
            let c = colors(ui);
            let font = FontId::new(TEXT_BODY, bold_family());
            let text = ui
                .painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), c.strong);
            let height = if crate::ui::TOUCH {
                crate::ui::TOUCH_TARGET
            } else {
                CONTROL_HEIGHT - 4.0
            };
            let size = Vec2::new(text.size().x + 2.0 * SPACE_M, height);
            let (rect, response) = ui.allocate_exact_size(size, Sense::click());
            if response.clicked() && !on {
                *value = *choice;
                changed = true;
            }
            let hover = ui.ctx().animate_bool_with_time(
                response.id.with("hover"),
                response.hovered(),
                HOVER_SECONDS,
            );
            let fill = if on {
                c.selected
            } else {
                Color32::TRANSPARENT.lerp_to_gamma(c.hover, hover)
            };
            let color = if on {
                c.strong
            } else {
                c.muted.lerp_to_gamma(c.strong, hover)
            };
            let painter = ui.painter();
            painter.rect_filled(rect, RADIUS_ROW, fill);
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                *label,
                font,
                color,
            );
            focus_ring(ui, &response, RADIUS_ROW);
            response.widget_info(|| WidgetInfo::selected(Role::Tab, true, on, *label));
            response.on_hover_cursor(CursorIcon::PointingHand);
        }
    });
    changed
}

/// Text tabs with the open one underlined in the accent, over a line across the width.
/// Returns whether the open tab changed.
pub fn tabs<T: Copy + PartialEq>(ui: &mut Ui, value: &mut T, choices: &[(T, &str)]) -> bool {
    let (changed, row) = tab_row(ui, value, choices);
    let y = row.bottom();
    ui.painter().hline(
        ui.max_rect().x_range(),
        y,
        Stroke::new(1.0, colors(ui).border),
    );
    ui.add_space(SPACE_M);
    changed
}

/// `tabs` without the line under it, for a title row. Returns whether the open tab
/// changed and the row's rect.
pub fn tab_row<T: Copy + PartialEq>(
    ui: &mut Ui,
    value: &mut T,
    choices: &[(T, &str)],
) -> (bool, Rect) {
    let mut changed = false;
    let row = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = SPACE_L;
        // Read the same way in a right-to-left title row.
        let mut choices: Vec<_> = choices.iter().collect();
        if ui.layout().prefer_right_to_left() {
            choices.reverse();
        }
        for (choice, label) in choices {
            let on = *value == *choice;
            let c = colors(ui);
            let font = FontId::new(TEXT_BODY, bold_family());
            let width = ui
                .painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), c.strong)
                .size()
                .x;
            let (rect, response) =
                ui.allocate_exact_size(Vec2::new(width, CONTROL_HEIGHT), Sense::click());
            if response.clicked() && !on {
                *value = *choice;
                changed = true;
            }
            let hover = ui.ctx().animate_bool_with_time(
                response.id.with("hover"),
                response.hovered(),
                HOVER_SECONDS,
            );
            let color = if on {
                c.strong
            } else {
                c.muted.lerp_to_gamma(c.strong, hover)
            };
            let painter = ui.painter();
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                *label,
                font,
                color,
            );
            if on {
                let line = Stroke::new(2.0, accent(ui).text(c.dark));
                painter.hline(rect.x_range(), rect.bottom() - 1.0, line);
            }
            focus_ring(ui, &response, RADIUS_ROW);
            response.widget_info(|| WidgetInfo::selected(Role::Tab, true, on, *label));
            response.on_hover_cursor(CursorIcon::PointingHand);
        }
    });
    (changed, row.response.rect)
}

/// The height `unsaved_bar` takes, to leave room for it under a page.
pub const UNSAVED_BAR: f32 = 52.0;

/// "Careful, you have unsaved changes" with Reset and Save, floating at the bottom of
/// what is in view. `nudge` (0 to 1) turns it red, for when someone tried to leave
/// before saving. Returns whether Reset and Save were clicked.
pub fn unsaved_bar(ui: &mut Ui, nudge: f32, can_save: bool) -> (bool, bool) {
    let view = ui.clip_rect();
    let x = ui.max_rect().x_range();
    let rect = Rect::from_min_max(
        egui::pos2(x.min, view.bottom() - UNSAVED_BAR - SPACE_S),
        egui::pos2(x.max, view.bottom() - SPACE_S),
    );
    let mut bar = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    let c = colors(ui);
    let fill = c.field.lerp_to_gamma(c.danger, nudge);
    bar.painter().rect_filled(rect, RADIUS, fill);
    bar.add_space(SPACE_M);
    let save = bar
        .add_enabled_ui(can_save, |ui| primary(ui, t!("common.save")))
        .inner
        .clicked();
    let reset = secondary(&mut bar, t!("page.reset")).clicked();
    bar.add_space(SPACE_S);
    // Strong text on the plain bar, white once it has turned red.
    let text = if nudge > 0.4 {
        super::ON_FILL
    } else {
        c.strong
    };
    bar.with_layout(Layout::left_to_right(Align::Center), |ui| {
        ui.add_space(SPACE_L);
        ui.add(Label::new(bold(t!("page.unsaved")).color(text)).truncate());
    });
    (reset, save)
}

fn dismissed_id(id: &str) -> Id {
    Id::unique(("rusttalk banner", id))
}

/// A tinted info line with an ℹ and a × that hides it until RustTalk restarts.
/// `id` tells banners apart.
pub fn banner(ui: &mut Ui, id: &str, text: &str) {
    let key = dismissed_id(id);
    if ui.data(|data| data.get_temp::<bool>(key)).unwrap_or(false) {
        return;
    }
    let tint = accent(ui).text(ui.visuals().dark_mode);
    let mut close = false;
    Frame::new()
        .fill(accent(ui).base.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0, accent(ui).base.gamma_multiply(0.6)))
        .corner_radius(RADIUS)
        .inner_margin(Margin::symmetric(SPACE_M as i8, SPACE_S as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("ℹ").color(tint).size(TEXT_BODY + 1.0));
                let room = ui.available_width() - CLOSE - SPACE_S;
                ui.scope(|ui| {
                    ui.set_max_width(room);
                    ui.add(Label::new(RichText::new(text).color(colors(ui).text)).wrap());
                });
                ui.add_space(ui.available_width() - CLOSE);
                close = small_close(ui, t!("common.dismiss")).clicked();
            });
        });
    ui.add_space(SPACE_S);
    if close {
        ui.data_mut(|data| data.insert_temp(key, true));
    }
}

/// The last section of a page: things that can't be undone, in a red outline.
pub fn danger_zone<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    page_section(ui, t!("page.danger_zone"));
    let c = colors(ui);
    Frame::new()
        .stroke(Stroke::new(1.0, c.danger))
        .corner_radius(RADIUS)
        .inner_margin(Margin::same(SPACE_L as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A section link under the open page in a sidebar, indented on a guide line; the
/// current one is highlighted and marks its part of the line in the accent.
pub fn nav_sub_row(ui: &mut Ui, label: &str, current: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().max(0.0), SUB_ROW),
        Sense::click(),
    );
    let c = colors(ui);
    let hover = ui.ctx().animate_bool_with_time(
        response.id.with("hover"),
        response.hovered(),
        HOVER_SECONDS,
    );
    let painter = ui.painter();
    let row = Rect::from_min_max(
        egui::pos2(rect.left() + SUB_TEXT_X - 8.0, rect.top()),
        rect.max,
    );
    painter.rect_filled(
        row,
        RADIUS_ROW,
        Color32::TRANSPARENT.lerp_to_gamma(c.hover_row(), hover),
    );
    let x = rect.left() + GUIDE_X;
    let line = if current {
        Stroke::new(2.0, accent(ui).text(c.dark))
    } else {
        Stroke::new(1.0, c.border)
    };
    painter.vline(x, rect.y_range(), line);
    let color = if current {
        c.strong
    } else {
        c.muted.lerp_to_gamma(c.strong, hover)
    };
    let font = if current {
        FontId::new(TEXT_SMALL + 1.0, bold_family())
    } else {
        FontId::proportional(TEXT_SMALL + 1.0)
    };
    let galley = painter.layout(
        label.to_owned(),
        font,
        color,
        (rect.right() - rect.left() - SUB_TEXT_X).max(0.0),
    );
    let at = egui::pos2(
        rect.left() + SUB_TEXT_X,
        rect.center().y - galley.size().y / 2.0,
    );
    painter.with_clip_rect(rect).galley(at, galley, color);
    focus_ring(ui, &response, RADIUS_ROW);
    response.widget_info(|| WidgetInfo::selected(Role::Link, true, current, label));
    response.on_hover_cursor(CursorIcon::PointingHand)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_section_whose_top_passed_is_current() {
        let tops = [100.0, 400.0, 900.0];
        assert_eq!(current_section(&tops, 0.0, false), 0);
        assert_eq!(current_section(&tops, 390.0, false), 1);
        assert_eq!(current_section(&tops, 1000.0, false), 2);
        assert_eq!(current_section(&tops, 390.0, true), 2);
        assert_eq!(current_section(&[], 0.0, true), 0);
    }

    /// The Friends header's tabs in Dutch, the longest words, with one pending
    /// request: on a 390 pt phone they wrap instead of running off the screen.
    #[test]
    fn pill_tabs_wrap_on_a_phone() {
        use egui_kittest::{Harness, kittest::Queryable};
        let dutch = |key: &str| {
            (include_str!("../../locales/nl.txt").lines())
                .find_map(|line| line.strip_prefix(key)?.strip_prefix(" = "))
                .unwrap()
                .to_owned()
        };
        let labels = [
            dutch("status.online"),
            dutch("friends.tab_all"),
            dutch("friends.tab_pending_count").replace("{number}", "1"),
            dutch("friends.tab_blocked"),
        ];
        let title = format!("👥 {}", dutch("friends.title"));
        let mut open = 0;
        let width = 390.0;
        let h = Harness::builder()
            .with_size(Vec2::new(width, 200.0))
            .with_context_setup(crate::ui::install)
            .build_ui(move |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add(egui::Label::new(crate::ui::title(&title)));
                    ui.add_space(SPACE_S);
                    ui.separator();
                    ui.add_space(SPACE_S);
                    let choices: Vec<(usize, &str)> =
                        labels.iter().map(String::as_str).enumerate().collect();
                    pill_tabs(ui, &mut open, &choices);
                });
            });
        let tabs: Vec<_> = h.get_all_by_role(Role::Tab).map(|t| t.rect()).collect();
        assert_eq!(tabs.len(), 4);
        for tab in &tabs {
            assert!(tab.right() <= width, "{tab:?} runs off a {width} pt screen");
        }
    }
}
