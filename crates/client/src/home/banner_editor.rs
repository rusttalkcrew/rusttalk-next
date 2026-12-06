//! The banner editor (#782): style, colours, two sliders, Shuffle and going back to
//! the default from my key, with a live preview, or an uploaded picture (#813) moved
//! into place. Opened from Settings → Profile.

use eframe::egui::{
    self, Rect, Sense, Slider, TextureHandle, TextureOptions, Ui, Vec2, pos2, vec2,
};
use image::RgbaImage;

use super::Home;
use crate::{
    banner::{Banner, Mine, SLIDER_MAX, STYLES, Style},
    files::Ask,
    server::Picture,
    ui,
};

const PREVIEW_HEIGHT: f32 = 80.0;

/// The open editor: a draft that only goes out on Save.
pub struct Dialog {
    draft: Mine,
    picture: Picked,
}

/// What Save does with my banner picture.
enum Picked {
    /// Leave it as it is.
    Keep,
    /// Upload this one: a picked file at the working size and where its strip sits.
    New {
        image: RgbaImage,
        position: f32,
        texture: Option<TextureHandle>,
    },
    Remove,
}

pub fn open(home: &mut Home) {
    home.banner_editor = Some(Dialog {
        draft: home.voice.audio.snapshot().banner,
        picture: Picked::Keep,
    });
}

/// A file picked for my banner picture, while the editor is open.
pub fn picked(home: &mut Home, image: RgbaImage) {
    if let Some(open) = &mut home.banner_editor {
        open.picture = Picked::New {
            image,
            position: 0.5,
            texture: None,
        };
    }
}

/// The part of a picture of `size` that covers `area`, centred.
fn cover_uv(size: Vec2, area: Vec2) -> Rect {
    let (picture, tile) = (size.x / size.y.max(1.0), area.x / area.y.max(1.0));
    if picture > tile {
        let part = tile / picture;
        Rect::from_x_y_ranges((1.0 - part) / 2.0..=(1.0 + part) / 2.0, 0.0..=1.0)
    } else {
        let part = picture / tile;
        Rect::from_x_y_ranges(0.0..=1.0, (1.0 - part) / 2.0..=(1.0 + part) / 2.0)
    }
}

/// A banner in `rect`: the uploaded picture when there is one, else the drawn `banner`.
pub fn paint(ui: &Ui, rect: Rect, picture: Option<&Picture>, banner: &Banner) {
    paint_rounded(
        ui,
        rect,
        picture,
        banner,
        egui::CornerRadius::same(ui::RADIUS_S),
    );
}

/// `paint` with its own corners, for a banner along a card's rounded edge.
pub fn paint_rounded(
    ui: &Ui,
    rect: Rect,
    picture: Option<&Picture>,
    banner: &Banner,
    corners: egui::CornerRadius,
) {
    let Some(picture) = picture else {
        crate::banner::paint(ui.painter(), rect, banner, corners);
        return;
    };
    let [width, height] = picture.first.0.size;
    let uv = cover_uv(vec2(width as f32, height as f32), rect.size());
    egui::Image::new(&super::frame_when(ui, picture, false))
        .uv(uv)
        .corner_radius(corners)
        .paint_at(ui, rect);
}

/// A picked file's strip at its position, as Save will upload it.
fn paint_new(
    ui: &Ui,
    rect: Rect,
    image: &RgbaImage,
    position: f32,
    texture: &mut Option<TextureHandle>,
) {
    let texture = texture.get_or_insert_with(|| {
        let size = [image.width() as usize, image.height() as usize];
        let color = egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw());
        ui.ctx()
            .load_texture("banner-picture", color, TextureOptions::LINEAR)
    });
    let (width, height) = (image.width(), image.height());
    let (x, y, w, h) = crate::crop::banner_strip(width, height, position);
    let (width, height) = (width as f32, height as f32);
    let strip = Rect::from_min_max(
        pos2(x as f32 / width, y as f32 / height),
        pos2((x + w) as f32 / width, (y + h) as f32 / height),
    );
    let cover = cover_uv(vec2(w as f32, h as f32), rect.size());
    let uv = Rect::from_min_max(
        strip.lerp_inside(cover.min.to_vec2()),
        strip.lerp_inside(cover.max.to_vec2()),
    );
    egui::Image::new(&*texture)
        .uv(uv)
        .corner_radius(ui::RADIUS_S)
        .paint_at(ui, rect);
}

/// What `mine` draws for me: the chosen banner, or the default from my key.
pub fn shown(mine: Mine, me: &[u8; 32]) -> Banner {
    if mine.chosen {
        mine.banner.clamped()
    } else {
        Banner::from_key(me)
    }
}

/// The banner in a strip as wide as `ui`.
pub fn preview(ui: &mut Ui, picture: Option<&Picture>, banner: &Banner, height: f32) {
    let size = vec2(ui.available_width(), height);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    paint(ui, rect, picture, banner);
}

fn style_label(style: Style) -> &'static str {
    match style {
        Style::Waves | Style::Unknown => t!("banner.waves"),
        Style::Rings => t!("banner.rings"),
        Style::Stars => t!("banner.stars"),
        Style::Pixels => t!("banner.pixels"),
    }
}

fn slider(ui: &mut Ui, value: &mut u8, label: &str, low: &str, high: &str) {
    ui.label(ui::bold(label));
    ui.horizontal(|ui| {
        ui.label(ui::caption(low));
        let slider = Slider::new(value, 0..=SLIDER_MAX).show_value(false);
        ui.add(slider)
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Slider, true, label));
        ui.label(ui::caption(high));
    });
}

pub fn dialog(ctx: &egui::Context, home: &mut Home) {
    let Some(mut open) = home.banner_editor.take() else {
        return;
    };
    let me = *home.identity.certificate.person_id();
    let current = home.my_banner_picture();
    let (mut save, mut cancel, mut upload) = (false, false, false);
    let ((), dismissed) = ui::dialog(ctx, "banner-editor", t!("banner.title"), |ui| {
        let before = open.draft;
        let mut banner = shown(open.draft, &me);
        let size = vec2(ui.available_width(), PREVIEW_HEIGHT);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let kept = current
            .as_ref()
            .filter(|_| matches!(open.picture, Picked::Keep));
        match &mut open.picture {
            Picked::New {
                image,
                position,
                texture,
            } => paint_new(ui, rect, image, *position, texture),
            _ => paint(ui, rect, kept, &banner),
        }
        ui.add_space(ui::SPACE_S);
        let has_picture = kept.is_some() || matches!(open.picture, Picked::New { .. });
        ui.horizontal_wrapped(|ui| {
            upload = ui::secondary(ui, t!("banner.upload_picture")).clicked();
            if has_picture && ui::secondary(ui, t!("banner.remove_picture")).clicked() {
                open.picture = match (&open.picture, &current) {
                    (Picked::New { .. }, None) => Picked::Keep,
                    _ => Picked::Remove,
                };
            }
        });
        if let Picked::New {
            image, position, ..
        } = &mut open.picture
            && crate::crop::banner_movable(image.width(), image.height())
        {
            ui.add_space(ui::SPACE_S);
            let label = t!("banner.position");
            ui.label(ui::bold(label));
            ui.spacing_mut().slider_width = ui.available_width();
            let slider = Slider::new(position, 0.0..=1.0).show_value(false);
            ui.add(slider)
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Slider, true, label));
        }
        if has_picture {
            ui.add_space(ui::SPACE_S);
            ui.label(ui::caption(t!("banner.picture_note")));
            ui::footer(ui, |ui| {
                save = ui::primary(ui, t!("banner.save")).clicked();
                cancel = ui::secondary(ui, t!("common.cancel")).clicked();
            });
            return;
        }
        ui.add_space(ui::SPACE_M);
        ui.label(ui::bold(t!("banner.style")));
        let choices: Vec<_> = (STYLES.iter())
            .map(|style| (*style, style_label(*style), ""))
            .collect();
        ui::segmented(ui, &mut banner.style, &choices);
        ui.add_space(ui::SPACE_S);
        ui.label(ui::bold(t!("banner.colors")));
        ui.horizontal_wrapped(|ui| {
            for (index, accent) in ui::ACCENTS.iter().enumerate() {
                let picked = usize::from(banner.palette) == index;
                if ui::swatch(ui, accent, picked).clicked() {
                    banner.palette = index as u8;
                }
            }
        });
        ui.add_space(ui::SPACE_S);
        let (calm, wild) = (t!("banner.calm"), t!("banner.wild"));
        slider(ui, &mut banner.wild, t!("banner.energy"), calm, wild);
        let (fine, coarse) = (t!("banner.fine"), t!("banner.coarse"));
        slider(ui, &mut banner.coarse, t!("banner.size"), fine, coarse);
        ui.add_space(ui::SPACE_S);
        let mut reset = false;
        ui.horizontal_wrapped(|ui| {
            if ui::secondary(ui, t!("banner.shuffle")).clicked() {
                // A failing system RNG keeps the layout; nothing else depends on it.
                if let Ok(key) = rusttalk_core::keys::random_key()
                    && let Some(seed) = key.first_chunk::<4>()
                {
                    banner.seed = u32::from_le_bytes(*seed);
                }
            }
            reset = open.draft.chosen && ui::secondary(ui, t!("banner.use_default")).clicked();
        });
        if reset {
            open.draft = Mine::default();
        } else if open.draft.chosen || banner != shown(before, &me) {
            open.draft = Mine {
                picture: None,
                chosen: true,
                banner: banner.clamped(),
            };
        }
        ui::footer(ui, |ui| {
            save = ui::primary(ui, t!("banner.save")).clicked();
            cancel = ui::secondary(ui, t!("common.cancel")).clicked();
        });
    });
    if upload {
        home.files.ask(ctx, Ask::BannerPicture);
    }
    if save && !cancel && !dismissed {
        home.set_banner(open.draft);
        match open.picture {
            Picked::Keep => {}
            Picked::Remove => home.set_banner_picture(None),
            Picked::New {
                image, position, ..
            } => match crate::crop::banner(&image, position) {
                Ok(bytes) => home.set_banner_picture(Some(bytes)),
                Err(error) => {
                    tracing::warn!(error = %format_args!("{error:#}"), "banner picture failed");
                    home.error = Some(t!("banner.picture_failed").into());
                }
            },
        }
    } else if !cancel && !dismissed {
        home.banner_editor = Some(open);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_shows_until_one_is_chosen() {
        let me = [5; 32];
        assert_eq!(shown(Mine::default(), &me), Banner::from_key(&me));
        let chosen = Mine {
            picture: None,
            chosen: true,
            banner: Banner::default(),
        };
        assert_eq!(shown(chosen, &me), Banner::default());
        // A palette from a newer version picks a swatch this one has.
        let newer = Mine {
            picture: None,
            chosen: true,
            banner: Banner {
                palette: 200,
                ..Banner::default()
            },
        };
        assert!(usize::from(shown(newer, &me).palette) < crate::banner::palettes());
    }
}
