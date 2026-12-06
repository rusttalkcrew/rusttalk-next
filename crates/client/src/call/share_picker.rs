//! The "Share your screen" dialog: tabs for windows and whole screens, a grid of
//! pictures to pick from, and a footer with the stream's settings behind a gear.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align, Align2, ColorImage, CursorIcon, FontId, Label, Layout, Rect, Response, Role,
    Sense, Stroke, TextureHandle, TextureOptions, Ui, Vec2, WidgetInfo,
};

use super::{
    Home, Listing, Sharing, Voice, call_server, control_option, fill, note_shared_screen, panel,
    remember_screen_options,
};
use crate::{
    audio,
    net::Command,
    screen::{self, Kind, Options, Target},
    share, ui,
};

/// How wide the dialog grows on a roomy window: two pictures side by side.
const WIDTH: f32 = 940.0;
/// The narrowest picture before the grid drops to fewer columns.
const TILE_MIN: f32 = 380.0;
/// Room the title, tabs and footer take around the grid.
const AROUND_GRID: f32 = 280.0;
/// Pictures are made this wide, enough for a tile on a high-density screen.
const THUMB_WIDTH: u32 = 400;
/// Give up on pictures after this long; the rest keep their icon.
const THUMB_BUDGET: Duration = Duration::from_secs(10);

/// What the dialog shows besides its listing: the open tab and the pictures.
#[derive(Default)]
pub(super) struct Picker {
    tab: Tab,
    thumbs: Arc<Mutex<Thumbs>>,
    textures: HashMap<usize, TextureHandle>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Tab {
    #[default]
    Windows,
    Screens,
    Devices,
}

impl Tab {
    fn kind(self) -> Kind {
        match self {
            Self::Windows => Kind::Window,
            Self::Screens => Kind::Monitor,
            Self::Devices => Kind::Device,
        }
    }
}

/// Pictures by their place in the listing. `listing` counts listings, so a worker
/// still busy with an older one stops instead of filling in the wrong pictures.
#[derive(Default)]
struct Thumbs {
    listing: u64,
    pictures: HashMap<usize, ColorImage>,
}

/// The ready-made settings of the gear menu, and Custom for anything else.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Gaming,
    Text,
    Custom,
}

impl Mode {
    fn of(options: &Options) -> Self {
        match (options.max_height, options.fps) {
            (Some(1440), 60) => Self::Gaming,
            (Some(1080), 30) => Self::Text,
            _ => Self::Custom,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Gaming => t!("call.mode_gaming"),
            Self::Text => t!("call.mode_text"),
            Self::Custom => t!("call.mode_custom"),
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Gaming => t!("call.mode_gaming_help"),
            Self::Text => t!("call.mode_text_help"),
            Self::Custom => t!("call.mode_custom_help"),
        }
    }

    /// The options of this mode; Custom keeps what is set.
    fn apply(self, options: &mut Options) {
        match self {
            Self::Gaming => (options.max_height, options.fps) = (Some(1440), 60),
            Self::Text => (options.max_height, options.fps) = (Some(1080), 30),
            Self::Custom => {}
        }
    }
}

/// List what can be shared, then make a picture of each in the background.
pub(super) fn list(ctx: &egui::Context, voice: &mut Voice) {
    let picker = &mut voice.picker;
    picker.textures.clear();
    let listing = {
        let mut thumbs = audio::lock(&picker.thumbs);
        thumbs.listing += 1;
        thumbs.pictures.clear();
        thumbs.listing
    };
    *audio::lock(&voice.targets) = Listing::Loading;
    let (targets, thumbs, ctx) = (voice.targets.clone(), picker.thumbs.clone(), ctx.clone());
    thread::spawn(move || {
        let screens = screen::targets();
        if let Err(error) = &screens {
            tracing::warn!(error = %format_args!("{error:#}"), "listing screens failed");
        }
        // Cameras and capture cards, where the system lists screens itself (not the
        // Linux picker). Listed apart from screens, so a denied screen recording on
        // macOS still leaves the cameras. Tests never open real devices.
        let portal = screens
            .as_ref()
            .is_ok_and(|found| found.iter().any(|t| t.kind == Kind::Portal));
        let devices = if cfg!(not(test)) && !portal {
            screen::devices().unwrap_or_else(|error| {
                tracing::debug!(%error, "no devices to share");
                Vec::new()
            })
        } else {
            Vec::new()
        };
        let found = match screens {
            Ok(mut found) => {
                found.extend(devices);
                Ok(found)
            }
            Err(_) if !devices.is_empty() => Ok(devices),
            Err(error) => Err(error),
        };
        let sources = found.as_ref().ok().cloned();
        let found = found.map_or(Listing::Failed, Listing::Found);
        let current = keep_if_current(&targets, &thumbs, listing, found);
        // Tests must never capture the real screen; other systems have no pictures yet.
        if let Some(sources) = sources.filter(|_| current && cfg!(all(windows, not(test)))) {
            make_thumbs(&sources, &thumbs, listing, &ctx);
        }
        ctx.request_repaint();
    });
}

/// Store `found` unless the dialog was closed or opened again since `listing` began:
/// pictures match entries by place, so an older listing would pair them with the wrong one.
fn keep_if_current(
    targets: &Mutex<Listing<Target>>,
    thumbs: &Mutex<Thumbs>,
    listing: u64,
    found: Listing<Target>,
) -> bool {
    // Targets before pictures, the order the dialog takes them in.
    let mut targets = audio::lock(targets);
    let current = audio::lock(thumbs).listing == listing;
    if current {
        *targets = found;
    }
    current
}

/// Close the dialog and stop its pictures: on dismissal, on sharing and when the call ends.
pub(super) fn close(voice: &mut Voice) {
    voice.share_screen = None;
    voice.changing_screen = false;
    voice.picker.textures.clear();
    let mut thumbs = audio::lock(&voice.picker.thumbs);
    thumbs.listing += 1;
    thumbs.pictures.clear();
}

/// One picture after another, so a slow window doesn't hold up the rest for long.
fn make_thumbs(sources: &[Target], thumbs: &Mutex<Thumbs>, listing: u64, ctx: &egui::Context) {
    let start = Instant::now();
    for (at, source) in sources.iter().enumerate() {
        if audio::lock(thumbs).listing != listing || start.elapsed() > THUMB_BUDGET {
            return;
        }
        // Opening a device lights it up and takes long: it keeps its icon.
        if matches!(source.kind, Kind::Portal | Kind::Device) {
            continue;
        }
        let Ok(picture) = screen::thumbnail(source, THUMB_WIDTH) else {
            continue;
        };
        let size = [picture.width as usize, picture.height as usize];
        let image = ColorImage::from_rgba_unmultiplied(size, &picture.rgba);
        let mut thumbs = audio::lock(thumbs);
        if thumbs.listing != listing {
            return;
        }
        thumbs.pictures.insert(at, image);
        ctx.request_repaint();
    }
}

/// The dialog, while `voice.share_screen` is set.
pub fn screen_dialog(ctx: &egui::Context, home: &mut Home) {
    // A moderator's mute also takes a stream's sound.
    let muted = call_server(home).is_some_and(|server| server.voice_muted(&server.dir.me));
    let voice = &mut home.voice;
    if muted {
        voice.stream_audio.clear();
    }
    if voice.share_screen.is_none() {
        return;
    }
    let changing = voice.changing_screen;
    let title = if changing {
        t!("call.change_share")
    } else {
        t!("call.share_screen")
    };
    let mut share = None;
    let ((), dismissed) = ui::dialog_wide(ctx, "share screen", title, WIDTH, |ui| {
        share = body(ui, voice, changing, muted);
    });
    let Some((options, _)) = home.voice.share_screen else {
        return;
    };
    let shared = share.is_some();
    if let Some(target) = share {
        note_shared_screen(&mut home.voice, &target, options, !changing);
        if changing {
            if let Some(server) = call_server(home) {
                server.send(Command::ChangeScreen(target, options.remote_control));
                home.voice.sharing = Sharing::Changing;
            }
        } else {
            let mut settings = home.voice.audio.settings();
            remember_screen_options(&mut settings, options);
            home.voice.audio.set_settings(settings);
            if let Some(server) = call_server(home) {
                let audio = home.voice.stream_audio.clone();
                server.send(Command::ShareScreen(target, options, audio));
                home.voice.sharing = Sharing::Starting;
            }
        }
    }
    if shared || dismissed {
        close(&mut home.voice);
    }
}

/// Everything inside the dialog. Returns what to share once it is picked.
fn body(ui: &mut Ui, voice: &mut Voice, changing: bool, muted: bool) -> Option<Target> {
    let targets = voice.targets.clone();
    let targets = audio::lock(&targets);
    let mut share = None;
    // Linux lists one entry that opens the system's own picker.
    let portal = match &*targets {
        Listing::Loading => {
            ui.spinner();
            None
        }
        Listing::Failed => {
            ui.weak(t!("call.screens_failed"));
            None
        }
        Listing::Found(found) => {
            let portal = found.iter().position(|t| t.kind == Kind::Portal);
            if portal.is_none() {
                share = grid(ui, voice, found);
            }
            portal
        }
    };
    let Some((options, picked)) = &mut voice.share_screen else {
        return None;
    };
    if rusttalk_core::screen::linux_remote_control() || rusttalk_core::screen::mac_remote_control()
    {
        control_option(ui, &mut options.remote_control);
    }
    let found = match &*targets {
        Listing::Found(found) => Some(found),
        _ => None,
    };
    // A pick on the other tab isn't shown, so Share must not send it.
    let tab = voice.picker.tab.kind();
    let target = found.and_then(|found| match portal {
        Some(at) => found.get(at),
        None => found.get((*picked)?).filter(|t| t.kind == tab),
    });
    let mut refresh = false;
    ui::footer(ui, |ui| {
        let label = if portal.is_some() {
            t!("call.choose_share")
        } else if changing {
            t!("call.switch")
        } else {
            t!("call.share")
        };
        let button = ui.add_enabled_ui(target.is_some(), |ui| ui::primary(ui, label));
        if button.inner.clicked() {
            share = target.cloned();
        }
        // A change keeps the quality, frame rate and sound the share started with.
        if changing {
            return;
        }
        let gear = ui::icon_button(
            ui,
            "⚙",
            t!("call.stream_settings"),
            ui::Look::Ghost,
            Vec2::splat(ui::ICON_BUTTON),
        );
        let opening = !ui::menu_open(&gear);
        let sound = voice.supported && !muted;
        ui::menu_up(&gear, true, |m| {
            *options = settings_menu(m, *options);
            if sound {
                m.submenu("🔊", t!("call.stream_sound"), |m| {
                    let (apps, again) =
                        panel::sound_rows(m, &voice.apps, &voice.stream_audio, true);
                    refresh |= again;
                    if let Some(apps) = apps {
                        voice.stream_audio = apps;
                    }
                });
            } else {
                let tip = if muted {
                    t!("call.server_muted")
                } else {
                    t!("call.needs_windows_11")
                };
                m.add(
                    ui::Item::new("🔊", t!("call.stream_sound"))
                        .hint(tip)
                        .enabled(false),
                );
            }
        });
        refresh |= sound && opening && ui::menu_open(&gear);
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            summary(ui, options, &voice.stream_audio);
        });
    });
    if refresh {
        fill(ui.ctx(), &voice.apps, "apps", share::list);
    }
    share
}

/// The gear's choices: a ready-made mode, or quality, frame rate and cursor one by one.
fn settings_menu(m: &mut ui::Menu, now: Options) -> Options {
    let mut options = now;
    m.caption(t!("call.stream_mode"));
    let mode = Mode::of(&now);
    for choice in [Mode::Gaming, Mode::Text, Mode::Custom] {
        let item = ui::Item::new("", choice.label())
            .hint(choice.hint())
            .picked(mode == choice);
        if m.add(item).clicked() {
            choice.apply(&mut options);
        }
    }
    m.separator();
    let rows = panel::screen_option_rows(m, now);
    if rows != now {
        options = rows;
    }
    options
}

/// The mode in bold over its numbers and the sound, like "1080p • 30 FPS • No sound".
fn summary(ui: &mut Ui, options: &Options, sound: &[share::App]) {
    let quality = super::screen_qualities()
        .into_iter()
        .find(|q| q.0 == options.max_height)
        .map_or("", |q| q.1);
    let line = format!(
        "{quality} • {} FPS • {}",
        options.fps,
        panel::sound_summary(sound)
    );
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.add(Label::new(ui::bold(Mode::of(options).label())).truncate());
        ui.add(Label::new(ui::caption(&line)).truncate());
    });
}

/// The tabs and the pictures of the open one. Returns a double-clicked entry.
fn grid(ui: &mut Ui, voice: &mut Voice, found: &[Target]) -> Option<Target> {
    let windows_label = format!("🗗  {}", t!("call.windows"));
    let screens_label = format!("🖥  {}", t!("call.screens"));
    let devices_label = format!("📷  {}", t!("call.devices"));
    let picker = &mut voice.picker;
    let choices = [
        (Tab::Windows, windows_label.as_str(), ""),
        (Tab::Screens, screens_label.as_str(), ""),
        (Tab::Devices, devices_label.as_str(), ""),
    ];
    let windows = found.iter().any(|t| t.kind == Kind::Window);
    // Without windows to show (some systems list none), start on the screens.
    if !windows && picker.tab == Tab::Windows {
        picker.tab = Tab::Screens;
    }
    ui::segmented(ui, &mut picker.tab, &choices);
    ui.add_space(ui::SPACE_S);
    let kind = picker.tab.kind();
    {
        let mut thumbs = audio::lock(&picker.thumbs);
        for (at, image) in thumbs.pictures.drain() {
            let texture =
                ui.ctx()
                    .load_texture(format!("share thumb {at}"), image, TextureOptions::LINEAR);
            picker.textures.insert(at, texture);
        }
    }
    let picked = &mut voice.share_screen.as_mut()?.1;
    let width = ui.available_width();
    let gap = ui::SPACE_M;
    // Two side by side even on a phone; three on a wide window.
    let columns = if width < 2.0 * 140.0 + gap {
        1
    } else {
        (((width + gap) / (TILE_MIN + gap)).floor() as usize).clamp(2, 3)
    };
    let tile = (width - gap * (columns - 1) as f32) / columns as f32;
    let mut share = None;
    let entries: Vec<_> = (found.iter().enumerate())
        .filter(|(_, t)| t.kind == kind)
        .collect();
    if entries.is_empty() {
        ui.weak(t!("call.nothing_to_share"));
    }
    // The grid scrolls on its own, so the footer stays in view.
    // About a row and a half: the next row peeks out, so it is clear the grid scrolls.
    let row = tile * 9.0 / 16.0 + ui::CONTROL_HEIGHT + ui::SPACE_S;
    let room = (ui.ctx().content_rect().height() - AROUND_GRID).clamp(tile * 0.6, 1.5 * row);
    egui::ScrollArea::vertical()
        .id_salt(("share grid", kind == Kind::Window))
        .max_height(room)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for row in entries.chunks(columns) {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for (at, target) in row {
                        let texture = picker.textures.get(at);
                        let response = tile_ui(ui, target, texture, tile, *picked == Some(*at));
                        if response.clicked() {
                            *picked = Some(*at);
                        }
                        if response.double_clicked() {
                            share = Some((*target).clone());
                        }
                    }
                });
                ui.add_space(ui::SPACE_S);
            }
        });
    share
}

/// One entry: its picture (or an icon) in a rounded box, and its name under it.
fn tile_ui(
    ui: &mut Ui,
    target: &Target,
    texture: Option<&TextureHandle>,
    width: f32,
    picked: bool,
) -> Response {
    let c = ui::colors(ui);
    let a = ui::accent(ui);
    let picture = Vec2::new(width, width * 9.0 / 16.0);
    let name_height = ui::CONTROL_HEIGHT;
    let (rect, response) =
        ui.allocate_exact_size(picture + Vec2::new(0.0, name_height), Sense::click());
    let frame = Rect::from_min_size(rect.min, picture);
    let painter = ui.painter_at(rect);
    let radius = ui::RADIUS;
    painter.rect_filled(frame, radius, c.field);
    let icon = match target.kind {
        Kind::Monitor => "🖥",
        Kind::Device => "📷",
        Kind::Window | Kind::Portal => "🗗",
    };
    match texture {
        Some(texture) => {
            let size = texture.size_vec2();
            let scale = (frame.width() / size.x).min(frame.height() / size.y);
            let shown = Rect::from_center_size(frame.center(), size * scale);
            let image = egui::Image::new(texture).corner_radius(radius);
            image.paint_at(ui, shown);
        }
        None => {
            painter.text(
                frame.center(),
                Align2::CENTER_CENTER,
                icon,
                FontId::proportional(32.0),
                c.muted,
            );
        }
    }
    let hover =
        ui.ctx()
            .animate_bool_with_time(response.id.with("hover"), response.hovered(), 0.12);
    if hover > 0.0 {
        painter.rect_filled(
            frame,
            radius,
            egui::Color32::from_black_alpha((90.0 * hover) as u8),
        );
        let label = t!("call.share_select");
        let font = FontId::new(ui::TEXT_BODY, ui::bold_family());
        let text = painter.layout_no_wrap(label.to_owned(), font, egui::Color32::BLACK);
        let pill = Rect::from_center_size(
            frame.center(),
            text.size() + Vec2::new(2.0 * ui::SPACE_L, ui::SPACE_M),
        );
        let white = egui::Color32::WHITE.gamma_multiply(hover);
        painter.rect_filled(pill, ui::RADIUS, white);
        painter.galley(
            pill.center() - text.size() / 2.0,
            text,
            egui::Color32::BLACK.gamma_multiply(hover),
        );
    }
    let stroke = if picked {
        Stroke::new(2.0, a.base)
    } else {
        Stroke::new(1.0, c.border)
    };
    painter.rect_stroke(frame, radius, stroke, egui::StrokeKind::Inside);
    // Painted, not laid out: a label here would move the next tile in the row.
    let middle = frame.bottom() + name_height / 2.0;
    let glyph = painter.text(
        egui::pos2(frame.left(), middle),
        Align2::LEFT_CENTER,
        icon,
        FontId::proportional(ui::TEXT_CAPTION),
        c.muted,
    );
    let left = glyph.right() + ui::SPACE_XS;
    let mut job = egui::text::LayoutJob::single_section(
        target.name.clone(),
        egui::TextFormat::simple(FontId::new(ui::TEXT_BODY, ui::bold_family()), c.strong),
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width((frame.right() - left).max(0.0));
    let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
    let top = middle - galley.size().y / 2.0;
    painter.galley(egui::pos2(left, top), galley, c.strong);
    response.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, picked, &target.name));
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// Open the dialog on `targets` instead of this computer's screens and windows.
#[cfg(test)]
pub(crate) fn open_with(voice: &mut Voice, targets: Vec<Target>) {
    voice.share_screen = Some((super::screen_options(&voice.audio.settings()), None));
    voice.stream_audio = voice.default_stream_audio();
    *audio::lock(&voice.targets) = Listing::Found(targets);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_follow_the_options() {
        let mut options = Options::default();
        Mode::Gaming.apply(&mut options);
        assert_eq!(Mode::of(&options), Mode::Gaming);
        Mode::Text.apply(&mut options);
        assert_eq!(Mode::of(&options), Mode::Text);
        options.fps = 15;
        assert_eq!(Mode::of(&options), Mode::Custom);
        let before = options;
        Mode::Custom.apply(&mut options);
        assert_eq!(options, before);
    }

    #[test]
    fn an_older_listing_finishing_last_is_ignored() {
        let targets = Mutex::new(Listing::Loading);
        let thumbs = Mutex::new(Thumbs::default());
        // The dialog opened twice; the second listing finishes first.
        audio::lock(&thumbs).listing = 2;
        assert!(keep_if_current(
            &targets,
            &thumbs,
            2,
            Listing::Found(vec![Target::for_tests("new", Kind::Window)])
        ));
        assert!(!keep_if_current(
            &targets,
            &thumbs,
            1,
            Listing::Found(vec![Target::for_tests("old", Kind::Window)])
        ));
        match &*audio::lock(&targets) {
            Listing::Found(found) => assert_eq!(found[0].name, "new"),
            _ => panic!("the newer listing was replaced"),
        }
    }
}
