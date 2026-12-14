//! "Server tree" (#855): Direct messages and every server and folder as rows in one
//! list, each opening into its chats like a folder in a file explorer, in place of the
//! rail beside a channel list. Several can be open at once, so a click on any channel
//! opens it without switching servers first.
//!
//! The rows under a server are the channel list's own (`channel_rows`), and the ones
//! under Direct messages the DM list's (`dm_rows`); this module only adds the rows that
//! open them.

use eframe::egui::{
    self, Align2, FontId, Label, Rect, Response, RichText, Role, ScrollArea, Sense, Stroke, Ui,
    Vec2, WidgetInfo, emath::Rot2,
};

use super::{
    Home, Status, View, channel_rows, dm_rows, initials, paint_hovered, rail_order, server_menu,
    server_status, switcher_button,
};
use crate::{
    rail::{Entry, Folder, Row},
    ui,
};

/// `Settings::tree_open`'s key for the Direct messages row.
const DMS: &str = "dm";
/// A row's picture.
const ICON: f32 = 20.0;
/// How far a row's children sit in, with a guide line halfway.
const INDENT: f32 = 14.0;

impl Home {
    fn tree_open(&self, key: &str) -> bool {
        (self.voice.audio.snapshot().tree_open.iter()).any(|open| open == key)
    }

    fn toggle_tree(&mut self, key: &str) {
        let mut settings = self.voice.audio.settings();
        let open = &mut settings.tree_open;
        match open.iter().position(|open| open == key) {
            Some(at) => _ = open.remove(at),
            None => open.push(key.to_owned()),
        }
        // Servers that were left stay closed.
        let known: Vec<String> = (self.servers.iter())
            .map(|server| server.address.to_string())
            .collect();
        (settings.tree_open).retain(|open| open == DMS || known.contains(open));
        self.voice.audio.set_settings(settings);
    }
}

/// The sidebar as a tree: quick search, Direct messages, the servers, Add a server.
pub(super) fn show(ui: &mut Ui, home: &mut Home) {
    ui.add_space(6.0);
    if switcher_button(ui).clicked() {
        home.switcher.open();
    }
    ui.separator();
    let area = ScrollArea::vertical()
        .id_salt("server tree")
        .animated(false);
    area.show_viewport(ui, |ui, viewport| {
        ui.spacing_mut().item_spacing.y = 2.0;
        direct_messages(ui, home);
        ui.add_space(ui::SPACE_S);
        ui.horizontal(|ui| {
            ui.add_space(ui::SPACE_S);
            ui::caption_label(ui, t!("tree.servers"));
        });
        ui.add_space(ui::SPACE_XS);
        let mut rows = Vec::with_capacity(home.servers.len());
        for entry in home.rail() {
            let gone = match entry {
                Entry::Server(index) => {
                    let (row, gone) = server(ui, home, index, viewport);
                    rows.push((Row::Top(index), row));
                    gone
                }
                Entry::Folder(folder, members) => {
                    folder_rows(ui, home, &folder, &members, viewport, &mut rows)
                }
            };
            // Indices moved: the rest waits for the next frame.
            if gone {
                ui.ctx().request_repaint();
                return;
            }
        }
        rail_order::drag(ui, home, &rows);
        let adding = matches!(home.view, View::Join | View::Find);
        let label = t!("home.add_server");
        let add = node(ui, label, None, (adding, false), |ui| {
            glyph(ui, "+", ui::colors(ui).text)
        });
        super::add_server_menu(&add, home);
    });
}

fn direct_messages(ui: &mut Ui, home: &mut Home) {
    let open = home.tree_open(DMS);
    let here = matches!(home.view, View::Direct(_));
    let label = t!("home.direct_messages");
    let row = node(ui, label, Some(open), (here && !open, here), |ui| {
        glyph(ui, "💬", ui::colors(ui).text)
    });
    if !open {
        marks(ui, &row, home.dm_marks());
    }
    if row.clicked() {
        home.toggle_tree(DMS);
    }
    if open {
        children(ui, |ui| ui::dense(ui, |ui| dm_rows(ui, home, true)));
    }
}

/// A server's row and, while open, its channels under it. True when it was just left
/// (from its status, when it stopped), so the indices after it no longer hold.
fn server(ui: &mut Ui, home: &mut Home, index: usize, viewport: Rect) -> (Response, bool) {
    let server = &home.servers[index];
    let key = server.address.to_string();
    let open = home.tree_open(&key);
    let here = home.view == View::Server(index);
    let name = server.name().to_owned();
    // Keyed by the server, not the slot, so a menu or drag stays with it.
    let row = ui.push_id(server.known.server_id, |ui| {
        node(ui, &name, Some(open), (here && !open, here), |ui| {
            server_icon(ui, home, index)
        })
    });
    let row = rail_order::draggable(row.inner);
    let server = &home.servers[index];
    if matches!(server.status, Status::Offline | Status::Stopped(_)) {
        let at = row.rect.left_top() + Vec2::new(6.0 + ICON, 8.0);
        ui::unavailable_badge(ui, at, ui::colors(ui).side);
    }
    if !open {
        marks(ui, &row, home.server_marks(index));
    }
    if row.clicked() {
        home.toggle_tree(&key);
    }
    ui::context_menu(&row, |m| server_menu(m, home, index));
    let mut gone = false;
    if open {
        children(ui, |ui| {
            gone = !server_status(ui, home, index);
            if !gone {
                ui::dense(ui, |ui| channel_rows(ui, home, index, Some(viewport)));
            }
        });
    }
    (row, gone)
}

/// A folder's row and, while open, its servers under it. True when one was just left.
fn folder_rows(
    ui: &mut Ui,
    home: &mut Home,
    folder: &Folder,
    members: &[usize],
    viewport: Rect,
    rows: &mut Vec<(Row, Response)>,
) -> bool {
    let open = home.folder_open(&folder.id);
    let here = members.iter().any(|i| home.view == View::Server(*i));
    let name = home.folder_name(folder, members);
    let color = rail_order::folder_color(ui, folder);
    // Open, the server inside it says where you are.
    let row = ui.push_id(&folder.id, |ui| {
        node(
            ui,
            &name,
            Some(open),
            (here && !open, here && !open),
            |ui| glyph(ui, "🗀", color),
        )
    });
    let row = rail_order::draggable(row.inner);
    if !open {
        let marks_all = (members.iter())
            .map(|index| home.server_marks(*index))
            .fold((false, 0), |(unread, mentions), (u, m)| {
                (unread || u, mentions + m)
            });
        marks(ui, &row, marks_all);
    }
    if row.clicked() {
        home.toggle_folder(&folder.id);
    }
    ui::context_menu(&row, |m| rail_order::folder_menu(m, home, folder, members));
    rows.push((Row::Header(folder.id.clone()), row));
    let mut gone = false;
    if open {
        children(ui, |ui| {
            for &index in members {
                let (row, left) = server(ui, home, index, viewport);
                rows.push((Row::Member(folder.id.clone(), index), row));
                if left {
                    gone = true;
                    return;
                }
            }
        });
    }
    gone
}

/// A row that opens and closes (`open`), or a plain one (`None`): a picture, the name
/// and a chevron that points down while open.
///
/// `here` marks the server (or folder, or Direct messages) holding the open chat with an
/// accent bar and a stronger name, also while it is open.
fn node(
    ui: &mut Ui,
    label: &str,
    open: Option<bool>,
    (selected, here): (bool, bool),
    icon: impl FnOnce(&mut Ui),
) -> Response {
    let c = ui::colors(ui);
    let size = Vec2::new(ui.available_width(), ui::ROW_HEIGHT);
    let rect = Rect::from_min_size(ui.cursor().min, size);
    if selected {
        ui.painter().rect_filled(rect, ui::RADIUS_ROW, c.selected);
    }
    if here {
        let bar = Rect::from_center_size(
            egui::pos2(rect.left() + 1.5, rect.center().y),
            Vec2::new(3.0, 16.0),
        );
        ui.painter().rect_filled(bar, 1.5, ui::accent(ui).base);
    }
    let chevron = if open.is_some() { 18.0 } else { 0.0 };
    let row = ui::row_button(ui, ui::ROW_HEIGHT, label, |ui| {
        ui.add_space(ui::SPACE_XS);
        icon(ui);
        ui.add_space(ui::SPACE_XS);
        ui.scope(|ui| {
            ui.set_max_width((ui.available_width() - chevron).max(0.0));
            let color = if selected || here { c.strong } else { c.text };
            let text = RichText::new(label).color(color).family(ui::bold_family());
            ui.add(Label::new(text).truncate().selectable(false));
        });
    });
    if let Some(open) = open {
        let turn = ui
            .ctx()
            .animate_bool_with_time(row.id.with("open"), open, ui::STATE_SECONDS);
        let center = egui::pos2(row.rect.right() - 14.0, row.rect.center().y);
        // Right while closed, turning down as it opens.
        let angle = turn * std::f32::consts::FRAC_PI_2;
        let point = |x: f32, y: f32| center + Rot2::from_angle(angle) * Vec2::new(x, y);
        let points = vec![point(-2.5, -5.0), point(2.5, 0.0), point(-2.5, 5.0)];
        let stroke = Stroke::new(1.6, c.muted.lerp_to_gamma(c.text, 0.5));
        ui.painter().line(points, stroke);
        (row.ctx).accesskit_node_builder(row.id, |node| node.set_expanded(open));
    }
    row.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    row
}

/// The rows under an open one, set in with a guide line beside them.
fn children(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let left = ui.cursor().left();
    let inner = ui.horizontal_top(|ui| {
        ui.add_space(INDENT);
        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            add(ui);
        });
    });
    let rect = inner.response.rect;
    let x = left + INDENT / 2.0;
    let stroke = Stroke::new(1.0, ui::colors(ui).border);
    ui.painter()
        .vline(x, (rect.top() + 2.0)..=(rect.bottom() - 2.0), stroke);
    ui.add_space(ui::SPACE_XS);
}

/// A server's picture, or its initials on a tile.
fn server_icon(ui: &mut Ui, home: &Home, index: usize) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(ICON), Sense::hover());
    let server = &home.servers[index];
    let radius = ICON / 4.0;
    if let Some(icon) = &server.dir.icon {
        paint_hovered(ui, rect, icon, radius);
        return;
    }
    let c = ui::colors(ui);
    let text = if server.dir.server_name_pending {
        "🔒".to_owned()
    } else {
        initials(server.name()).chars().take(2).collect()
    };
    let painter = ui.painter();
    painter.rect_filled(rect, radius, c.main);
    let font = FontId::new(9.0, ui::bold_family());
    painter.text(rect.center(), Align2::CENTER_CENTER, text, font, c.text);
}

fn glyph(ui: &mut Ui, text: &str, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(ICON), Sense::hover());
    let font = FontId::proportional(15.0);
    (ui.painter()).text(rect.center(), Align2::CENTER_CENTER, text, font, color);
}

/// A closed row's unread pill and mention count, the count clear of the chevron.
fn marks(ui: &Ui, row: &Response, (unread, mentions): (bool, u32)) {
    if unread {
        ui::unread_pill(ui, row.rect, 4.0);
    }
    if mentions > 0 {
        let at = egui::pos2(row.rect.right() - 36.0, row.rect.center().y);
        ui::mention_badge(ui, at, mentions, ui::colors(ui).side);
    }
}
