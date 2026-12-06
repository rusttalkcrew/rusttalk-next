//! The banner editor (#782): style, colours, two sliders, Shuffle and going back to
//! the default from my key, with a live preview. Opened from Settings → Profile.

use eframe::egui::{self, Sense, Slider, Ui, vec2};

use super::Home;
use crate::{
    banner::{Banner, Mine, SLIDER_MAX, STYLES, Style},
    ui,
};

const PREVIEW_HEIGHT: f32 = 80.0;

/// The open editor: a draft that only goes out on Save.
pub struct Dialog {
    draft: Mine,
}

pub fn open(home: &mut Home) {
    home.banner_editor = Some(Dialog {
        draft: home.voice.audio.snapshot().banner,
    });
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
pub fn preview(ui: &mut Ui, banner: &Banner, height: f32) {
    let size = vec2(ui.available_width(), height);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    crate::banner::paint(ui.painter(), rect, banner);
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
    let (mut save, mut cancel) = (false, false);
    let ((), dismissed) = ui::dialog(ctx, "banner-editor", t!("banner.title"), |ui| {
        let before = open.draft;
        let mut banner = shown(open.draft, &me);
        preview(ui, &banner, PREVIEW_HEIGHT);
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
    if save && !cancel && !dismissed {
        home.set_banner(open.draft);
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
