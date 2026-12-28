//! Look settings: the interface's colours and the note colour palettes.

use crate::{color_from_hsv, generate_palette};
use egui::{Color32, Visuals};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, Debug)]
pub enum UiTheme {
    #[default]
    Dark,
    Light,
    Midnight,
    Forest,
    Rose,
}

impl UiTheme {
    pub const ALL: [(Self, &'static str); 5] = [
        (Self::Dark, "Dark"), (Self::Light, "Light"), (Self::Midnight, "Midnight"), (Self::Forest, "Forest"), (Self::Rose, "Rose"),
    ];

    pub fn colors(self) -> Colors {
        let c = |hex: u32| Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8);
        let of = |[bg, bar, card, ctl, hover, line, text, quiet, accent, chosen, on_accent]: [u32; 11], [good, warn, bad]: [u32; 3]| Colors {
            bg: c(bg), bar: c(bar), card: c(card), ctl: c(ctl), hover: c(hover), line: c(line), text: c(text), quiet: c(quiet),
            accent: c(accent), chosen: c(chosen), on_accent: c(on_accent), good: c(good), warn: c(warn), bad: c(bad),
        };
        const ON_DARK: [u32; 3] = [0x3ecf8e, 0xf5c04a, 0xff7a70];
        match self {
            Self::Dark => of([0x0f0e12, 0x17151b, 0x1b1920, 0x292630, 0x35313e, 0x2c2933, 0xf4f0e8, 0xa29ca9, 0xf5b400, 0x3b2d0b, 0x1b1503], ON_DARK),
            Self::Forest => of([0x08100b, 0x0f1a13, 0x132018, 0x1e3026, 0x284033, 0x21352a, 0xeff6f0, 0x94ab9b, 0x5fd08a, 0x143d25, 0x04160a], ON_DARK),
            Self::Midnight => of([0x0a0c16, 0x111420, 0x161a2a, 0x22283f, 0x2d3553, 0x262d45, 0xeff1fb, 0x98a1c0, 0x86a1ff, 0x1f2c60, 0x070c22], ON_DARK),
            Self::Rose => of([0x11080c, 0x1b0f14, 0x21141a, 0x341f29, 0x452a37, 0x38222c, 0xfbf0f4, 0xb798a4, 0xf27a9f, 0x4d1b2e, 0x22040e], ON_DARK),
            Self::Light => of([0xe6e4e9, 0xf6f5f8, 0xffffff, 0xe9e6ed, 0xdcd8e2, 0xd9d5df, 0x1d1b22, 0x645e6c, 0xe0a000, 0xfbe8b4, 0x1b1503], [0x1e9e63, 0x855800, 0xc62828]),
        }
    }

    /// Makes `ctx` draw in this theme: what our own controls ask `colors` for, and egui's own (menus' frames, the
    /// colour picker) as close to it as its settings go.
    pub fn apply(self, ctx: &egui::Context) {
        use egui::{CornerRadius, FontFamily, FontId, Shadow, Stroke, TextStyle};
        let c = self.colors();
        ctx.data_mut(|d| d.insert_temp(colors_id(), c));
        let light = self == Self::Light;
        ctx.set_theme(if light { egui::Theme::Light } else { egui::Theme::Dark });
        ctx.all_styles_mut(|s| {
            let heavy = FontFamily::Name(crate::cjk::HEAVY.into());
            s.text_styles = [
                (TextStyle::Heading, FontId::new(19.0, heavy)),
                (TextStyle::Body, FontId::proportional(15.0)),
                (TextStyle::Button, FontId::proportional(15.0)),
                (TextStyle::Small, FontId::proportional(13.0)),
                (TextStyle::Monospace, FontId::monospace(13.0)),
            ].into();
            let mut v = if light { Visuals::light() } else { Visuals::dark() };
            v.weak_text_color = Some(c.quiet);
            v.hyperlink_color = c.accent;
            (v.panel_fill, v.window_fill, v.extreme_bg_color, v.faint_bg_color) = (c.bar, c.card, c.bg, c.bg);
            (v.warn_fg_color, v.error_fg_color) = (c.warn, c.bad);
            (v.window_corner_radius, v.menu_corner_radius) = (CornerRadius::same(11), CornerRadius::same(8));
            (v.window_stroke, v.window_shadow, v.popup_shadow) = (Stroke::NONE, Shadow::NONE, Shadow::NONE);
            (v.selection.bg_fill, v.selection.stroke) = (c.chosen, Stroke::new(1.0_f32, c.text));
            v.slider_trailing_fill = true;
            let w = &mut v.widgets;
            for (w, fill) in [(&mut w.noninteractive, c.card), (&mut w.inactive, c.ctl), (&mut w.hovered, c.hover), (&mut w.active, c.hover), (&mut w.open, c.ctl)] {
                (w.bg_fill, w.weak_bg_fill, w.bg_stroke, w.fg_stroke) = (fill, fill, Stroke::NONE, Stroke::new(1.0_f32, c.text));
                (w.corner_radius, w.expansion) = (CornerRadius::same(8), 0.0);
            }
            w.noninteractive.bg_stroke = Stroke::new(1.0_f32, c.line); // (separators)
            s.visuals = v;
        });
    }
}

/// Every colour of the interface: one tint for all surfaces and one accent.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Colors {
    /// Behind everything, and the sunken parts of cards.
    pub bg: Color32,
    pub bar: Color32,
    pub card: Color32,
    /// Buttons, tracks and fields, and those under the mouse.
    pub ctl: Color32,
    pub hover: Color32,
    pub line: Color32,
    pub text: Color32,
    pub quiet: Color32,
    pub accent: Color32,
    /// Behind what is chosen, with `text` on it.
    pub chosen: Color32,
    pub on_accent: Color32,
    pub good: Color32,
    pub warn: Color32,
    pub bad: Color32,
}

impl Colors {
    /// The done part of a progress bar, which has text on it: the accent, but darker (lighter in Light).
    pub fn filled(&self) -> Color32 { self.ctl.lerp_to_gamma(self.accent, 0.4) }
}

fn colors_id() -> egui::Id { egui::Id::new("kimrashi_colors") }

/// The colours of the theme applied last.
pub fn colors(ctx: &egui::Context) -> Colors {
    ctx.data(|d| d.get_temp(colors_id())).unwrap_or_else(|| UiTheme::Dark.colors())
}

/// How well one colour can be told from the other, 1 to 21 (WCAG's contrast ratio; text needs 4.5).
#[cfg(test)]
pub fn contrast(a: Color32, b: Color32) -> f32 {
    let light = |c: Color32| { let c = egui::Rgba::from(c); 0.2126 * c.r() + 0.7152 * c.g() + 0.0722 * c.b() };
    let (a, b) = (light(a), light(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, Debug)]
pub enum NotePalette {
    /// Golden-ratio hue steps: neighbouring tracks always contrast.
    #[default]
    Golden,
    /// Evenly spaced hues around the wheel.
    Rainbow,
    /// A short hand-picked list, repeated.
    Fixed,
    /// Hue by pitch, violet (low) to red (high).
    Pitch,
    /// `Settings::custom_colors`, looped over every channel and track.
    Custom,
}

const RAINBOW: [Color32; 7] = [
    Color32::from_rgb(0xFF, 0x4D, 0x4D), // red
    Color32::from_rgb(0xFF, 0x9A, 0x3D), // orange
    Color32::from_rgb(0xFF, 0xE0, 0x3D), // yellow
    Color32::from_rgb(0x4D, 0xDB, 0x5C), // green
    Color32::from_rgb(0x3D, 0xA9, 0xFF), // blue
    Color32::from_rgb(0x6A, 0x5C, 0xFF), // indigo
    Color32::from_rgb(0xC0, 0x5C, 0xFF), // violet
];

impl NotePalette {
    pub const ALL: [(Self, &'static str); 5] = [
        (Self::Golden, "Golden"), (Self::Rainbow, "Rainbow"), (Self::Fixed, "Fixed list"), (Self::Pitch, "By pitch"), (Self::Custom, "Custom"),
    ];

    /// `count` colors, one per (track, channel) pair. `rainbow` is how many steps the rainbow has.
    pub fn colors(self, count: usize, custom: &[[u8; 3]], rainbow: usize) -> Vec<Color32> {
        match self {
            // Pitch colors come from `pitch_color`; these only back the unused by-channel/track paths.
            Self::Golden | Self::Pitch => generate_palette(count),
            // `rainbow` steps from red to violet (7 is the hand-picked set), looped over however many channels or tracks there are.
            Self::Rainbow if rainbow == RAINBOW.len() => looped(&RAINBOW, count),
            Self::Rainbow => {
                let n = rainbow.max(2);
                looped(&(0..n).map(|i| color_from_hsv(0.8 * i as f32 / (n - 1) as f32, 0.75, 1.0)).collect::<Vec<_>>(), count)
            }
            Self::Fixed => looped(&generate_palette(8), count),
            Self::Custom if custom.is_empty() => generate_palette(count),
            Self::Custom => looped(&custom.iter().map(|&[r, g, b]| Color32::from_rgb(r, g, b)).collect::<Vec<_>>(), count),
        }
    }
}

/// `count` colors cycling through `list`, each lap shifted one along so a run of
/// `list.len()` things doesn't repeat the same order forever.
fn looped(list: &[Color32], count: usize) -> Vec<Color32> {
    let n = list.len();
    (0..count).map(|i| list[(i + i / n) % n]).collect()
}

/// Violet at `lo` through red at `hi`.
pub fn pitch_color(pitch: u8, lo: u8, hi: u8) -> Color32 {
    let t = (pitch.saturating_sub(lo)) as f32 / (hi.saturating_sub(lo)).max(1) as f32;
    color_from_hsv(0.78 * (1.0 - t.min(1.0)), 0.65, 0.95)
}

/// Choices for the rainbow's number of steps.
pub const RAINBOW_SIZES: [usize; 8] = [7, 12, 16, 24, 32, 48, 64, 128];

pub const MAX_CUSTOM: usize = 256;

pub fn default_custom() -> Vec<[u8; 3]> {
    generate_palette(16).into_iter().map(|c| [c.r(), c.g(), c.b()]).collect()
}

/// `count` pleasant random colors: golden-ratio hue steps from a random start.
pub fn random_colors(count: usize) -> Vec<[u8; 3]> {
    use rand_core::{OsRng, RngCore};
    let unit = |r: u32| r as f32 / u32::MAX as f32;
    let (mut hue, s, v) = (unit(OsRng.next_u32()), 0.5 + 0.3 * unit(OsRng.next_u32()), 0.85 + 0.1 * unit(OsRng.next_u32()));
    (0..count).map(|_| {
        hue = (hue + 0.618_034).fract();
        let c = color_from_hsv(hue, s, v);
        [c.r(), c.g(), c.b()]
    }).collect()
}

/// `count` colors drawn at random from the image at `path` (no repeats until its colors run out).
pub fn random_from_png(path: &str, count: usize) -> Option<Vec<[u8; 3]>> {
    use rand_core::{OsRng, RngCore};
    let mut pool = colors_from_png(&std::fs::read(path).ok()?, 4096).ok()?;
    for i in (1..pool.len()).rev() {
        pool.swap(i, OsRng.next_u32() as usize % (i + 1));
    }
    Some(pool.into_iter().cycle().take(count).collect())
}

/// The distinct opaque colors of a PNG in reading order (so a strip of swatches gives its
/// swatches), at most `limit`.
pub fn colors_from_png(bytes: &[u8], limit: usize) -> Result<Vec<[u8; 3]>, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or("image too large")?];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    let channels = info.color_type.samples();
    let mut out: Vec<[u8; 3]> = Vec::new();
    for px in buf[..info.buffer_size()].chunks_exact(channels) {
        let (rgb, alpha) = match channels {
            1 => ([px[0]; 3], 255),
            2 => ([px[0]; 3], px[1]),
            3 => ([px[0], px[1], px[2]], 255),
            _ => ([px[0], px[1], px[2]], px[3]),
        };
        if alpha > 0 && !out.contains(&rgb) {
            out.push(rgb);
            if out.len() == limit { break; }
        }
    }
    if out.is_empty() { Err("no opaque pixels".into()) } else { Ok(out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_theme_can_be_read() {
        for (t, name) in UiTheme::ALL {
            let c = t.colors();
            for on in [c.bg, c.bar, c.card, c.ctl, c.hover, c.chosen] { assert!(contrast(c.text, on) >= 4.5, "{name}"); }
            for on in [c.bg, c.bar, c.card, c.ctl, c.hover] { assert!(contrast(c.quiet, on) >= 4.45, "{name}"); }
            for on in [c.bar, c.card] { for s in [c.warn, c.bad] { assert!(contrast(s, on) >= 4.5, "{name}"); } }
            assert!(contrast(c.on_accent, c.accent) >= 4.5, "{name}");
            assert!(contrast(c.text, c.filled()) >= 4.5, "{name}: text on a progress bar");
        }
    }

    #[test]
    fn dark_is_the_icons_charcoal_and_yellow() {
        let c = UiTheme::Dark.colors();
        assert_eq!((c.bg, c.accent), (Color32::from_rgb(0x0f, 0x0e, 0x12), Color32::from_rgb(0xf5, 0xb4, 0x00)));
    }

    #[test]
    fn applying_a_theme_hands_its_colors_to_every_control() {
        let ctx = egui::Context::default();
        assert_eq!(colors(&ctx), UiTheme::Dark.colors(), "before the first theme");
        for (t, name) in UiTheme::ALL {
            t.apply(&ctx);
            assert_eq!(colors(&ctx), t.colors(), "{name}");
            assert_eq!(ctx.style().visuals.panel_fill, t.colors().bar, "{name}");
        }
    }

    #[test]
    fn palettes_fill_the_count_and_pitch_spans_hues() {
        let custom = random_colors(5);
        for (p, _) in NotePalette::ALL {
            for n in [1, 8, 16, 40] {
                assert_eq!(p.colors(n, &custom, 7).len(), n);
            }
        }
        let r = NotePalette::Rainbow.colors(40, &custom, 7);
        assert_eq!(r[7], r[1]); // each lap shifts one along
        assert_ne!(r[0], r[1]);
        let big = NotePalette::Rainbow.colors(64, &custom, 64);
        assert_eq!(big.iter().collect::<std::collections::HashSet<_>>().len(), 64); // every step its own hue
        let mut data = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut data, 3, 1);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&[255, 0, 0, 0, 255, 0, 255, 0, 0]).unwrap();
        }
        assert_eq!(colors_from_png(&data, MAX_CUSTOM).unwrap(), vec![[255, 0, 0], [0, 255, 0]]);
        assert_ne!(pitch_color(21, 21, 108), pitch_color(108, 21, 108));
    }
}
