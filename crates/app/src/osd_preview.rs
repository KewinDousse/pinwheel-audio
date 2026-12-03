//! The on-screen display as it will show, drawn live in its settings card.
//!
//! The panel comes from the same [`render`] as the real display, at the
//! window's scale, so it has its real size. The strip is smaller than a
//! screen: top, centre and bottom only show the side the panel goes to.

use crate::osd;
use eframe::egui::{self, Color32, ColorImage, TextureHandle, TextureOptions};
use pinwheel_core::i18n::Lang;
use pinwheel_core::osd::{Content, Fonts, Look, Rgb, image_top, render, replay};
use pinwheel_core::settings::{OsdSettings, OsdStyle};
use pinwheel_core::volume::VolumeState;
use std::time::{Duration, Instant};

/// Tall enough for the three positions to stand apart with the tallest
/// panel, the big number's.
const HEIGHT: f32 = 280.0;
const RADIUS: u8 = 4;
/// Distance from the top or bottom of the strip to the panel.
const EDGE_MARGIN: f32 = 20.0;
/// Shown when the default output's volume cannot be read.
const SAMPLE: VolumeState = VolumeState {
    level: 0.4,
    muted: false,
};
/// A dark blue desktop, top then bottom, whatever the window's theme.
const BACKDROP: [Color32; 2] = [Color32::from_rgb(0x1F, 0x3E, 0x63), Color32::from_rgb(0x0E, 0x1C, 0x31)];

pub struct Preview {
    fonts: Fonts,
    accent: Rgb,
    backdrop: Option<TextureHandle>,
    panel: Option<(Key, TextureHandle)>,
    /// When the duration last changed: the panel holds that long, fades
    /// out, then comes back.
    replay: Option<Instant>,
}

/// What the panel's image depends on.
#[derive(Clone, Copy, PartialEq)]
struct Key {
    style: OsdStyle,
    lang: Lang,
    scale: f32,
    volume: VolumeState,
}

impl Preview {
    /// Reads the system fonts, so it is built when the card first opens.
    pub fn new(accent: Rgb) -> Self {
        Self {
            fonts: osd::system_fonts(),
            accent,
            backdrop: None,
            panel: None,
            replay: None,
        }
    }

    /// Plays the hold and the fade again, as the duration just changed.
    pub fn replay(&mut self) {
        self.replay = Some(Instant::now());
    }

    /// `volume` is the default output's, when it could be read.
    pub fn show(&mut self, ui: &mut egui::Ui, settings: &OsdSettings, lang: Lang, volume: Option<VolumeState>) {
        let (strip, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), HEIGHT), egui::Sense::hover());
        let backdrop = self.backdrop.get_or_insert_with(|| {
            let pixels = BACKDROP.iter().flat_map(|c| [*c, *c]).collect();
            let image = ColorImage::new([2, 2], pixels);
            ui.ctx()
                .load_texture("osd-preview-backdrop", image, TextureOptions::LINEAR)
        });
        // Samples the middle of the edge texels, so the gradient spans the strip.
        let uv = egui::Rect::from_min_max(egui::pos2(0.25, 0.25), egui::pos2(0.75, 0.75));
        egui::Image::new((backdrop.id(), strip.size()))
            .uv(uv)
            .corner_radius(RADIUS)
            .paint_at(ui, strip);

        let hold = Duration::from_millis(u64::from(settings.duration_ms));
        let share = match self.replay.and_then(|start| replay(start.elapsed(), hold)) {
            Some((share, steady)) => {
                ui.ctx().request_repaint_after(steady);
                share
            }
            None => {
                self.replay = None;
                1.0
            }
        };
        let alpha = f32::from(settings.opacity) / 100.0 * share;

        let scale = ui.ctx().pixels_per_point();
        let key = Key {
            style: settings.style,
            lang,
            scale,
            volume: volume.unwrap_or(SAMPLE),
        };
        let panel = match &self.panel {
            Some((k, texture)) if *k == key => texture,
            _ => {
                let look = Look {
                    style: key.style,
                    scale: key.scale,
                    accent: self.accent,
                    lang: key.lang,
                };
                let pixmap = render(&Content::Volume(key.volume), look, &self.fonts);
                let size = [pixmap.width() as usize, pixmap.height() as usize];
                let image = ColorImage::from_rgba_premultiplied(size, pixmap.data());
                let texture = ui.ctx().load_texture("osd-preview", image, TextureOptions::NEAREST);
                &self.panel.insert((key, texture)).1
            }
        };

        let size = panel.size_vec2() / scale;
        let margins = (EDGE_MARGIN, EDGE_MARGIN);
        let y = image_top(settings.position, strip.top(), strip.bottom(), size.y, margins, 1.0);
        // On whole pixels, so the image keeps the sharpness it was drawn with.
        let snap = |v: f32| (v * scale).round() / scale;
        let min = egui::pos2(snap(strip.center().x - size.x / 2.0), snap(y));
        let full = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        ui.painter_at(strip).image(
            panel.id(),
            egui::Rect::from_min_size(min, size),
            full,
            Color32::WHITE.gamma_multiply(alpha),
        );
    }
}
