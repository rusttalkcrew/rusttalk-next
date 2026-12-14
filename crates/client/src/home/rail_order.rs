//! The server rail's order and folders, as drawn and dragged (#737, #738). The model is
//! in `rail`.
//!
//! `Home::servers` keeps its order, since views and dialogs point into it by index; the
//! rail shows it as `Settings::server_order` and `server_folders` say, synced between
//! devices.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontId, Id as UiId, Rect, Response, Sense, Shape, Stroke,
    StrokeKind, Ui, Vec2, vec2,
};
use url::Url;

use super::{Home, View};
use crate::{
    rail::{self, Entry, Folder, Item, Mark, Place, Row},
    ui,
};

impl Home {
    fn addresses(&self) -> Vec<&str> {
        self.servers.iter().map(|s| s.address.as_str()).collect()
    }

    pub(super) fn rail(&self) -> Vec<Entry> {
        let settings = self.voice.audio.snapshot();
        let order = &settings.server_order;
        rail::layout(&self.addresses(), order, &settings.server_folders)
    }

    /// Show the rail like this here and on the other devices.
    pub(super) fn save_rail(&mut self, entries: &[Entry]) {
        let mut settings = self.voice.audio.settings();
        let saved = (&settings.server_order[..], &settings.server_folders[..]);
        let (order, folders) = rail::save(entries, &self.addresses(), saved);
        if settings.server_order == order && settings.server_folders == folders {
            return;
        }
        (settings.server_order, settings.server_folders) = (order, folders);
        self.voice.audio.set_settings(settings);
        self.publish_settings();
    }

    /// Whether a new folder fits, so making one never pushes out a folder this device
    /// doesn't show.
    pub(super) fn folder_room(&self, entries: &[Entry]) -> bool {
        let settings = self.voice.audio.snapshot();
        let saved = (&settings.server_order[..], &settings.server_folders[..]);
        rail::folder_room(entries, &self.addresses(), saved)
    }

    /// Move a server or folder one place up or down.
    pub(super) fn rail_step(&mut self, item: &Item, up: bool) {
        if let Some(entries) = rail::step(&self.rail(), item, up) {
            self.save_rail(&entries);
        }
    }

    /// Whether it can move up and down from where it is.
    pub(super) fn can_step(&self, item: &Item) -> (bool, bool) {
        let entries = self.rail();
        let can = |up| rail::step(&entries, item, up).is_some();
        (can(true), can(false))
    }

    pub(super) fn folder_open(&self, id: &str) -> bool {
        (self.voice.audio.snapshot().open_folders.iter()).any(|open| open == id)
    }

    pub(super) fn toggle_folder(&mut self, id: &str) {
        let mut settings = self.voice.audio.settings();
        let open = &mut settings.open_folders;
        if open.iter().any(|open| open == id) {
            open.retain(|open| open != id);
        } else {
            open.push(id.to_owned());
        }
        // Folders that are gone stay closed.
        let folders = settings.server_folders.clone();
        (settings.open_folders).retain(|open| folders.iter().any(|f| f.id == *open));
        self.voice.audio.set_settings(settings);
    }

    pub(super) fn edit_folder(&mut self, id: &str, name: &str, color: &str) {
        let mut settings = self.voice.audio.settings();
        let Some(folder) = (settings.server_folders.iter_mut()).find(|f| f.id == id) else {
            return;
        };
        folder.name = name.trim().chars().take(rail::MAX_NAME).collect();
        folder.color = color.to_owned();
        self.voice.audio.set_settings(settings);
        self.publish_settings();
    }

    /// What the folder is called: its name, else its servers'.
    pub(super) fn folder_name(&self, folder: &Folder, members: &[usize]) -> String {
        if !folder.name.trim().is_empty() {
            return folder.name.chars().take(rail::MAX_NAME).collect();
        }
        let names: Vec<&str> = members.iter().map(|i| self.servers[*i].name()).collect();
        if names.is_empty() {
            t!("rail.folder").to_owned()
        } else {
            names.join(", ")
        }
    }
}

fn new_folder_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let nanos = now.map_or(0, |since| since.as_nanos() as u64);
    format!("{nanos:x}-{:x}", NEXT.fetch_add(1, Ordering::Relaxed))
}

pub(super) fn folder_color(ui: &Ui, folder: &Folder) -> Color32 {
    (ui::ACCENTS.iter())
        .find(|accent| accent.id == folder.color)
        .map_or(ui::accent(ui).base, |accent| accent.base)
}

/// A folder's button and, while open, its servers under it on a tinted band.
pub(super) fn folder(
    ui: &mut Ui,
    home: &mut Home,
    folder: &Folder,
    members: &[usize],
    rows: &mut Vec<(Row, Response)>,
) {
    let open = home.folder_open(&folder.id);
    let color = folder_color(ui, folder);
    let band = ui.painter().add(Shape::Noop);
    let selected = !open && members.iter().any(|i| home.view == View::Server(*i));
    // Keyed by the folder, like server buttons, so a menu or drag stays with it.
    let header = ui.push_id(&folder.id, |ui| {
        folder_button(ui, home, members, open, selected, color)
    });
    let header = draggable(header.inner);
    let name = home.folder_name(folder, members);
    let header = super::rail_label(header, &name, false);
    (header.ctx).accesskit_node_builder(header.id, |node| node.set_expanded(open));
    if !open {
        let marks = (members.iter())
            .map(|index| home.server_marks(*index))
            .fold((false, 0), |(unread, mentions), (u, m)| {
                (unread || u, mentions + m)
            });
        super::rail_marks(ui, &header, selected, marks);
    }
    if header.clicked() {
        home.toggle_folder(&folder.id);
    }
    ui::context_menu(&header, |m| folder_menu(m, home, folder, members));
    // Under the header and its servers, in a column or in a row.
    let mut band_rect = header.rect;
    rows.push((Row::Header(folder.id.clone()), header));
    if !open {
        return;
    }
    for &index in members {
        let button = super::server_button(ui, home, index);
        band_rect = band_rect.union(button.rect);
        rows.push((Row::Member(folder.id.clone(), index), button));
    }
    let rect = band_rect.expand(4.0);
    let fill = color.gamma_multiply(0.22);
    ui.painter().set(
        band,
        Shape::rect_filled(rect, rect.width().min(rect.height()) / 3.0, fill),
    );
}

/// Open: a folder in the folder's colour. Closed: up to four of its servers, small.
fn folder_button(
    ui: &mut Ui,
    home: &Home,
    members: &[usize],
    open: bool,
    selected: bool,
    color: Color32,
) -> Response {
    let size = super::rail_look(ui).button();
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let c = ui::colors(ui);
    let ctx = ui.ctx();
    let hover = ctx.animate_bool_with_time(
        response.id.with("hover"),
        response.hovered(),
        ui::HOVER_SECONDS,
    );
    let selected_t =
        ctx.animate_bool_with_time(response.id.with("selected"), selected, ui::STATE_SECONDS);
    let radius = super::rail_radius(size, hover.max(selected_t));
    let painter = ui.painter();
    if open {
        painter.rect_filled(rect, radius, c.main.lerp_to_gamma(color, 0.16 * hover));
        let font = FontId::proportional(size / 2.0);
        painter.text(rect.center(), Align2::CENTER_CENTER, "🗀", font, color);
    } else {
        let fill = color.gamma_multiply(0.35 + 0.15 * hover);
        painter.rect_filled(rect, radius, fill);
        // A slim button's tiles are smaller, like the button.
        let scale = size / super::RAIL_BUTTON;
        let inner = rect.shrink(7.0 * scale);
        let gap = 4.0 * scale;
        let tile = (inner.width() - gap) / 2.0;
        for (at, index) in members.iter().take(4).enumerate() {
            let offset = vec2((at % 2) as f32, (at / 2) as f32) * (tile + gap);
            let tile_rect = Rect::from_min_size(inner.min + offset, Vec2::splat(tile));
            let server = &home.servers[*index];
            match &server.dir.icon {
                Some(icon) => super::paint_hovered(ui, tile_rect, icon, tile / 3.0),
                None => {
                    painter.rect_filled(tile_rect, tile / 3.0, c.main);
                    let first: String = super::initials(server.name()).chars().take(1).collect();
                    let font = FontId::proportional((tile * 0.65).max(6.0));
                    painter.text(
                        tile_rect.center(),
                        Align2::CENTER_CENTER,
                        first,
                        font,
                        c.text,
                    );
                }
            }
        }
    }
    super::paint_rail_outline(ui, rect, radius, hover, selected_t, false);
    ui::focus_ring(ui, &response, radius as u8);
    response.on_hover_cursor(CursorIcon::PointingHand)
}

pub(super) fn folder_menu(m: &mut ui::Menu, home: &mut Home, folder: &Folder, members: &[usize]) {
    if m.item("⚙", t!("rail.folder_settings")).clicked() {
        let name = folder.name.chars().take(rail::MAX_NAME).collect();
        home.dialog = Some(super::Dialog::Folder(
            folder.id.clone(),
            name,
            folder.color.clone(),
        ));
    }
    let item = Item::Folder(folder.id.clone());
    let (up, down) = home.can_step(&item);
    if up && m.item("⬆", t!("home.move_server_up")).clicked() {
        home.rail_step(&item, true);
    }
    if down && m.item("⬇", t!("home.move_server_down")).clicked() {
        home.rail_step(&item, false);
    }
    m.separator();
    if !members.is_empty() && m.item("🗁", t!("rail.remove_folder")).clicked() {
        home.save_rail(&rail::ungroup(&home.rail(), &folder.id));
    }
}

/// The rail items in a server's menu: move it up or down, into a folder or out of one.
pub(super) fn server_menu(m: &mut ui::Menu, home: &mut Home, index: usize) {
    let item = Item::Server(index);
    let (up, down) = home.can_step(&item);
    if up && m.item("⬆", t!("home.move_server_up")).clicked() {
        home.rail_step(&item, true);
    }
    if down && m.item("⬇", t!("home.move_server_down")).clicked() {
        home.rail_step(&item, false);
    }
    let entries = home.rail();
    let current = rail::folder_of(&entries, index).map(|f| f.id.clone());
    let others: Vec<(String, String)> = (entries.iter())
        .filter_map(|entry| match entry {
            Entry::Folder(folder, members) if Some(&folder.id) != current.as_ref() => {
                Some((folder.id.clone(), home.folder_name(folder, members)))
            }
            _ => None,
        })
        .collect();
    let room = home.folder_room(&entries);
    let picked = m.submenu("🗀", t!("rail.move_to_folder"), |m| {
        let mut picked = None;
        for (id, name) in &others {
            if m.item("🗀", name).clicked() {
                picked = Some(Some(id.clone()));
            }
        }
        if room && m.item("+", t!("rail.new_folder")).clicked() {
            picked = Some(None);
        }
        picked
    });
    match picked.flatten() {
        Some(Some(id)) => {
            let place = Place::InFolder(id, None);
            home.save_rail(&rail::apply(&entries, &item, &place));
        }
        Some(None) => {
            let id = new_folder_id();
            home.save_rail(&rail::new_folder(&entries, index, id.clone()));
            home.toggle_folder(&id);
        }
        None => {}
    }
    if current.is_some() && m.item("🗁", t!("rail.remove_from_folder")).clicked() {
        home.save_rail(&rail::out_of_folder(&entries, index));
    }
}

/// The folder settings dialog: name and colour. True when saved.
pub(super) fn folder_dialog(
    ui: &mut Ui,
    name: &mut String,
    color: &mut String,
    close: &mut bool,
) -> bool {
    ui.label(t!("rail.folder_name_help"));
    let (_, entered) = super::name_field(ui, name);
    ui.add_space(ui::SPACE_S);
    ui.label(t!("rail.folder_color"));
    ui.horizontal_wrapped(|ui| {
        for accent in ui::ACCENTS {
            let response = ui::swatch(ui, accent, *color == accent.id);
            if response.clicked() {
                *color = accent.id.to_owned();
            }
        }
    });
    super::text_footer(ui, t!("common.save"), entered, close)
}

fn drag_id() -> UiId {
    UiId::unique("server rail drag")
}

/// What is being dragged, by something that stays put while servers come and go.
#[derive(Clone)]
enum Dragging {
    Server(Url),
    Folder(String),
}

/// Let the rail button be dragged; touch screens scroll the rail instead and use the menu.
pub(super) fn draggable(button: Response) -> Response {
    if ui::TOUCH {
        button
    } else {
        button.interact(Sense::click_and_drag())
    }
}

/// After the rail's buttons, as shown: follow a drag and, on release, save where it landed.
pub(super) fn drag(ui: &Ui, home: &mut Home, rows: &[(Row, Response)]) {
    if let Some((row, _)) = rows.iter().find(|(_, button)| button.drag_started()) {
        let dragging = match row {
            Row::Top(index) | Row::Member(_, index) => {
                Dragging::Server(home.servers[*index].address.clone())
            }
            Row::Header(id) => Dragging::Folder(id.clone()),
        };
        ui.data_mut(|data| data.insert_temp(drag_id(), dragging));
    }
    let Some(dragging) = ui.data(|data| data.get_temp::<Dragging>(drag_id())) else {
        return;
    };
    let found = rows.iter().find(|(row, _)| match (row, &dragging) {
        (Row::Top(index) | Row::Member(_, index), Dragging::Server(address)) => {
            (home.servers.get(*index)).is_some_and(|server| server.address == *address)
        }
        (Row::Header(id), Dragging::Folder(dragged)) => id == dragged,
        _ => false,
    });
    let Some((row, button)) = found else {
        ui.data_mut(|data| data.remove::<Dragging>(drag_id()));
        return;
    };
    let item = match row {
        Row::Top(index) | Row::Member(_, index) => Item::Server(*index),
        Row::Header(id) => Item::Folder(id.clone()),
    };
    // The others, without a dragged folder's servers.
    let others: Vec<(Row, Rect)> = (rows.iter())
        .filter(|(other, _)| other != row)
        .filter(|(other, _)| !matches!((other, &item), (Row::Member(f, _), Item::Folder(id)) if f == id))
        .map(|(other, button)| (other.clone(), button.rect))
        .collect();
    // The rail runs down, the bar (#851) across.
    let across = ui.layout().is_horizontal();
    let along = move |at: egui::Pos2| if across { at.x } else { at.y };
    let spans: Vec<(Row, f32, f32)> = (others.iter())
        .map(|(row, rect)| {
            let (start, end) = if across {
                (rect.left(), rect.right())
            } else {
                (rect.top(), rect.bottom())
            };
            (row.clone(), start, end)
        })
        .collect();
    // A merge makes a folder; its real ID is picked on release.
    let new_id = home.folder_room(&home.rail()).then_some("");
    let pointer = ui.ctx().pointer_interact_pos();
    // Let go outside the rail, as over the chat, nothing moves.
    let inside = pointer.filter(|at| ui.clip_rect().contains(*at));
    if button.drag_stopped() {
        ui.data_mut(|data| data.remove::<Dragging>(drag_id()));
        let Some(at) = inside else {
            return;
        };
        let (place, _) = rail::place_at(&spans, &item, along(at), new_id);
        let place = match place {
            Place::Merge(target, _) => Place::Merge(target, new_folder_id()),
            place => place,
        };
        home.save_rail(&rail::apply(&home.rail(), &item, &place));
        return;
    }
    ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    let accent = ui::accent(ui).base;
    let stroke = Stroke::new(3.0, accent);
    let mark = inside.map(|at| rail::place_at(&spans, &item, along(at), new_id).1);
    match mark {
        None => {}
        Some(Mark::Line(at)) if across => {
            ui.painter().vline(at, button.rect.y_range(), stroke);
        }
        Some(Mark::Line(at)) => {
            ui.painter().hline(button.rect.x_range(), at, stroke);
        }
        Some(Mark::Onto(at)) => {
            if let Some((_, rect)) = others.get(at) {
                let rect = rect.expand(2.0);
                let radius = rect.height() / 3.0;
                ui.painter()
                    .rect_stroke(rect, radius, stroke, StrokeKind::Outside);
            }
        }
    }
    // A copy of the button under the pointer.
    let label = match &item {
        Item::Server(index) => super::initials(home.servers[*index].name()),
        Item::Folder(_) => "🗀".to_owned(),
    };
    let Some(pointer) = pointer else {
        return;
    };
    let size = button.rect.size();
    egui::Area::new(drag_id().with("ghost"))
        .order(egui::Order::Tooltip)
        .fixed_pos(pointer - size / 2.0)
        .interactable(false)
        .show(ui.ctx(), |ui| {
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, size.x / 3.0, accent);
            let font = FontId::proportional(ui::TEXT_BODY);
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                label,
                font,
                Color32::WHITE,
            );
        });
}
