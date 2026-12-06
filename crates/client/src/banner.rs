//! Generated profile banners (#782): the app draws them from a few settings, so
//! nothing is uploaded and no image decoder sees what others send. Without settings
//! of their own, people get a banner made from their key.

use std::f32::consts::TAU;

use eframe::egui::{Color32, CornerRadius, Painter, Pos2, Rect, Shape, Stroke, pos2, vec2};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ui;

/// The most shapes one banner draws, whatever its settings say.
pub const MAX_SHAPES: usize = 240;
/// Sliders run from 0 to this.
pub const SLIDER_MAX: u8 = 100;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Style {
    #[default]
    Waves,
    Rings,
    Stars,
    Pixels,
    /// A style from a newer app, so my synced settings still read (#811). Drawn as
    /// Waves and never sent.
    #[serde(other)]
    Unknown,
}

pub const STYLES: [Style; 4] = [Style::Waves, Style::Rings, Style::Stars, Style::Pixels];

/// One palette per accent colour: background, main and light.
pub fn palettes() -> usize {
    ui::ACCENTS.len()
}

fn colors(palette: u8) -> [Color32; 3] {
    let accent = ui::ACCENTS[usize::from(palette) % palettes()];
    [accent.strong, accent.base, accent.tint]
}

/// What a banner is drawn from: about a dozen bytes, sealed as `Metadata::Banner`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Banner {
    pub style: Style,
    pub palette: u8,
    pub seed: u32,
    /// Calm (0) to wild (`SLIDER_MAX`).
    pub wild: u8,
    /// Fine (0) to coarse (`SLIDER_MAX`).
    pub coarse: u8,
}

impl Banner {
    /// The default for `person`: everything from a hash of their key.
    pub fn from_key(person: &[u8; 32]) -> Self {
        let digest = Sha256::new()
            .chain_update(b"rusttalk-banner-v1")
            .chain_update(person)
            .finalize();
        let [style, palette, wild, coarse, a, b, c, d, ..] = <[u8; 32]>::from(digest);
        Self {
            style: STYLES[usize::from(style) % STYLES.len()],
            palette,
            seed: u32::from_le_bytes([a, b, c, d]),
            wild: wild % (SLIDER_MAX + 1),
            coarse: coarse % (SLIDER_MAX + 1),
        }
        .clamped()
    }

    /// In range: a known style and palette, and sliders up to `SLIDER_MAX`.
    pub fn clamped(self) -> Self {
        let style = match self.style {
            Style::Unknown => Style::Waves,
            known => known,
        };
        Self {
            style,
            palette: (usize::from(self.palette) % palettes()) as u8,
            wild: self.wild.min(SLIDER_MAX),
            coarse: self.coarse.min(SLIDER_MAX),
            ..self
        }
    }

    pub fn sealed(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Someone's banner as decrypted; unreadable is none, so their default shows.
    pub fn received(clear: &[u8]) -> Option<Self> {
        serde_json::from_slice::<Self>(clear)
            .ok()
            .filter(|banner| banner.style != Style::Unknown)
            .map(Self::clamped)
    }
}

/// My banner setting, synced between my devices: `chosen` false shows the default
/// from my key. Never null, so going back to the default syncs too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mine {
    pub chosen: bool,
    pub banner: Banner,
    /// A SHA-256 of my uploaded banner picture (#813), shown instead of `banner`. The
    /// picture itself doesn't sync; each device gets it from a server that has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture: Option<[u8; 32]>,
}

impl Mine {
    /// What servers should store: the chosen banner, or none for the default.
    pub fn published(self) -> Option<Banner> {
        self.chosen.then(|| self.banner.clamped())
    }

    /// Whether this app can tell servers about it: not a style a newer device picked,
    /// which that device keeps sending.
    pub fn sendable(self) -> bool {
        !self.chosen || self.banner.style != Style::Unknown
    }
}

/// SplitMix64: small, fast and the same everywhere.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number in 0..1.
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
}

/// The shapes of `banner` in `rect`: at most `MAX_SHAPES` plus the background.
fn shapes(rect: Rect, banner: &Banner) -> Vec<Shape> {
    let banner = banner.clamped();
    let [back, main, light] = colors(banner.palette);
    let mut rng = Rng(u64::from(banner.seed));
    let wild = f32::from(banner.wild) / f32::from(SLIDER_MAX);
    let coarse = f32::from(banner.coarse) / f32::from(SLIDER_MAX);
    let (w, h) = (rect.width().max(1.0), rect.height().max(1.0));
    let pick = |rng: &mut Rng| {
        let color = if rng.next().is_multiple_of(2) {
            main
        } else {
            light
        };
        color.gamma_multiply(0.45 + 0.55 * rng.unit())
    };
    let mut out = vec![Shape::rect_filled(rect, ui::RADIUS_S, back)];
    match banner.style {
        Style::Waves | Style::Unknown => {
            let bands = 3 + (wild * 5.0) as usize;
            let amplitude = h * (0.06 + 0.22 * wild);
            let frequency = TAU / w * (1.0 + 3.0 * (1.0 - coarse));
            let width = 2.0 + 8.0 * coarse;
            for band in 0..bands {
                let base = rect.top() + h * (band as f32 + 0.5) / bands as f32;
                let phase = rng.unit() * TAU;
                let points: Vec<Pos2> = (0..=48)
                    .map(|step| {
                        let dx = w * step as f32 / 48.0;
                        let y = base + amplitude * (dx * frequency + phase).sin();
                        pos2(rect.left() + dx, y)
                    })
                    .collect();
                out.push(Shape::line(points, Stroke::new(width, pick(&mut rng))));
            }
        }
        Style::Rings => {
            let centers = 2 + (wild * 4.0) as usize;
            let step = 6.0 + 18.0 * coarse;
            let rings = ((w.max(h) / step) as usize).clamp(2, 12);
            'outer: for _ in 0..centers {
                let center = pos2(rect.left() + rng.unit() * w, rect.top() + rng.unit() * h);
                let color = pick(&mut rng);
                for ring in 1..=rings {
                    if out.len() > MAX_SHAPES {
                        break 'outer;
                    }
                    let stroke = Stroke::new(1.0 + 2.0 * coarse, color.gamma_multiply(0.8));
                    out.push(Shape::circle_stroke(center, step * ring as f32, stroke));
                }
            }
        }
        Style::Stars => {
            let count = (20.0 + 180.0 * wild * (1.0 - 0.5 * coarse)) as usize;
            for _ in 0..count.min(MAX_SHAPES) {
                let at = pos2(rect.left() + rng.unit() * w, rect.top() + rng.unit() * h);
                let radius = (0.8 + 2.6 * coarse) * (0.4 + rng.unit());
                out.push(Shape::circle_filled(at, radius, pick(&mut rng)));
            }
        }
        Style::Pixels => {
            // Bigger cells on wide banners, so the cap never leaves the last rows empty.
            let mut cell = 6.0 + 18.0 * coarse;
            let grid = |cell: f32| ((w / cell).ceil() as usize, (h / cell).ceil() as usize);
            for _ in 0..64 {
                let (cols, rows) = grid(cell);
                if cols.saturating_mul(rows) <= MAX_SHAPES {
                    break;
                }
                cell *= 1.1;
            }
            let (cols, rows) = grid(cell);
            let fill = 0.15 + 0.6 * wild;
            for index in 0..cols.saturating_mul(rows).min(MAX_SHAPES) {
                let color = pick(&mut rng);
                if rng.unit() > fill {
                    continue;
                }
                let (col, row) = (index % cols, index / cols);
                let min = rect.min + vec2(col as f32 * cell, row as f32 * cell);
                let cell = Rect::from_min_size(min, vec2(cell - 1.0, cell - 1.0));
                out.push(Shape::rect_filled(cell, 0.0, color));
            }
        }
    }
    out
}

/// Draw `banner` into `rect` with rounded `corners`. The shapes stay out of the corner
/// squares, so only the rounded background shows there.
pub fn paint(painter: &Painter, rect: Rect, banner: &Banner, corners: CornerRadius) {
    let clip = painter.clip_rect();
    let mut back = shapes(rect, banner);
    let rest = back.split_off(1);
    if let Some(Shape::Rect(shape)) = back.first_mut() {
        shape.corner_radius = corners;
    }
    painter.with_clip_rect(rect.intersect(clip)).extend(back);
    let top = f32::from(corners.nw.max(corners.ne));
    let bottom = f32::from(corners.sw.max(corners.se));
    let inner = rect.left() + top.max(bottom)..=rect.right() - top.max(bottom);
    // Bands that don't overlap: translucent shapes would show twice where they did.
    let bands = [
        Rect::from_x_y_ranges(rect.x_range(), rect.top() + top..=rect.bottom() - bottom),
        Rect::from_x_y_ranges(inner.clone(), rect.top()..=rect.top() + top),
        Rect::from_x_y_ranges(inner, rect.bottom() - bottom..=rect.bottom()),
    ];
    for band in bands.into_iter().filter(|band| band.is_positive()) {
        let band = band.intersect(clip);
        painter.with_clip_rect(band).extend(rest.iter().cloned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_come_from_the_key() {
        let ann = Banner::from_key(&[1; 32]);
        assert_eq!(ann, Banner::from_key(&[1; 32]));
        assert_ne!(ann, Banner::from_key(&[2; 32]));
        assert!(ann.wild <= SLIDER_MAX && usize::from(ann.palette) < palettes());
        // Going back to the default is a value too, so it syncs.
        assert_eq!(Mine::default().published(), None);
    }

    #[test]
    fn received_banners_are_clamped_or_ignored() {
        let mine = Banner {
            style: Style::Stars,
            palette: 2,
            seed: 7,
            wild: 40,
            coarse: 60,
        };
        assert_eq!(Banner::received(&mine.sealed()), Some(mine));
        let wild = br#"{"style":"pixels","palette":250,"wild":255,"coarse":200}"#;
        let wild = Banner::received(wild).unwrap();
        assert_eq!((wild.wild, wild.coarse), (SLIDER_MAX, SLIDER_MAX));
        assert!(usize::from(wild.palette) < palettes());
        assert_eq!(Banner::received(br#"{"style":"spirals"}"#), None);
        assert_eq!(Banner::received(b"\xff"), None);
    }

    #[test]
    fn a_style_from_a_newer_app_reads_as_waves_and_isnt_sent() {
        let newer: Mine =
            serde_json::from_str(r#"{"chosen":true,"banner":{"style":"spirals","seed":3}}"#)
                .unwrap();
        assert_eq!(newer.banner.style, Style::Unknown);
        assert_eq!(newer.banner.seed, 3);
        assert!(!newer.sendable());
        assert_eq!(newer.banner.clamped().style, Style::Waves);
        assert!(Mine::default().sendable());
    }

    #[test]
    fn pixels_fill_a_wide_banner_to_the_bottom() {
        let wide = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 80.0));
        let banner = Banner {
            style: Style::Pixels,
            wild: SLIDER_MAX,
            ..Banner::default()
        };
        let bottom = (shapes(wide, &banner).iter().skip(1))
            .map(|shape| shape.visual_bounding_rect().bottom())
            .fold(0.0, f32::max);
        assert!(bottom > 60.0, "{bottom}");
    }

    #[test]
    fn a_banner_looks_the_same_wherever_it_is_drawn() {
        let size = vec2(320.0, 80.0);
        let here = Rect::from_min_size(Pos2::ZERO, size);
        let there = Rect::from_min_size(pos2(517.0, 230.0), size);
        for style in STYLES {
            let banner = Banner {
                style,
                wild: SLIDER_MAX,
                ..Banner::default()
            };
            let moved: Vec<Rect> = (shapes(there, &banner).iter())
                .map(|shape| shape.visual_bounding_rect().translate(-there.min.to_vec2()))
                .collect();
            let drawn: Vec<Rect> = (shapes(here, &banner).iter())
                .map(Shape::visual_bounding_rect)
                .collect();
            assert_eq!(moved.len(), drawn.len());
            for (a, b) in moved.iter().zip(&drawn) {
                assert!((a.min - b.min).length() < 0.01, "{style:?}");
            }
        }
    }

    #[test]
    fn no_setting_draws_more_than_the_cap() {
        let big = Rect::from_min_size(Pos2::ZERO, vec2(4000.0, 4000.0));
        for style in STYLES {
            for (wild, coarse) in [(0, 0), (SLIDER_MAX, 0), (SLIDER_MAX, SLIDER_MAX)] {
                let banner = Banner {
                    style,
                    wild,
                    coarse,
                    ..Banner::default()
                };
                let count = shapes(big, &banner).len();
                assert!(
                    count <= MAX_SHAPES + 2,
                    "{style:?} {wild} {coarse}: {count}"
                );
            }
        }
    }
}
