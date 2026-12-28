//! The interface's fonts: Figtree, and for CJK text, which it has no glyphs for, fonts Windows already ships.
use ttf_parser::Face;

/// Installed CJK fonts, best first: (file, face index in a .ttc).
const CANDIDATES: [(&str, u32); 4] = [("msyh.ttc", 0), ("YuGothM.ttc", 0), ("malgun.ttf", 0), ("simsun.ttc", 0)];

fn load(candidates: &'static [(&'static str, u32)]) -> impl Iterator<Item = (&'static str, u32, Vec<u8>)> {
    let dir = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:/Windows".into())).join("Fonts");
    candidates.iter().filter_map(move |&(f, i)| Some((f, i, std::fs::read(dir.join(f)).ok()?)))
}

/// Font families beside egui's own two: Proportional is Figtree Medium, these are its heavier cuts.
pub const BOLD: &str = "bold";
pub const HEAVY: &str = "heavy";

/// Figtree first, then egui's fonts for what it lacks. `cjk`: with one Han font (YaHei has every Han and kana
/// glyph; SimSun, then Yu Gothic, stand in for it) and Malgun (Hangul) at the end. Reads ~33 MB then, and
/// leaks it, as egui copies owned font data.
pub fn definitions(cjk: bool) -> egui::FontDefinitions {
    use egui::{FontData, FontFamily};
    let mut fonts = egui::FontDefinitions::default();
    let fallback = fonts.families[&FontFamily::Proportional].clone();
    for (family, name, data) in [
        (FontFamily::Proportional, "Figtree-Medium", &include_bytes!("../assets/fonts/Figtree-Medium.ttf")[..]),
        (FontFamily::Name(BOLD.into()), "Figtree-SemiBold", &include_bytes!("../assets/fonts/Figtree-SemiBold.ttf")[..]),
        (FontFamily::Name(HEAVY.into()), "Figtree-ExtraBold", &include_bytes!("../assets/fonts/Figtree-ExtraBold.ttf")[..]),
    ] {
        fonts.font_data.insert(name.into(), FontData::from_static(data).into());
        fonts.families.insert(family, std::iter::once(name.to_owned()).chain(fallback.iter().cloned()).collect());
    }
    if cjk {
        let han = load(&[("msyh.ttc", 0), ("simsun.ttc", 0), ("YuGothM.ttc", 0)]).next();
        for (name, index, data) in han.into_iter().chain(load(&[("malgun.ttf", 0)])) {
            let mut d = FontData::from_static(data.leak());
            d.index = index;
            fonts.font_data.insert(name.into(), d.into());
            for list in fonts.families.values_mut() { list.push(name.into()); }
        }
    }
    fonts
}

/// Sets the fonts: at once without the CJK ones, which follow from a thread as they take a while to read.
pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(definitions(false));
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        ctx.set_fonts(definitions(true));
        ctx.request_repaint();
    });
}

/// One installed font that has every glyph of `text` (ffmpeg's drawtext takes a single file), else the
/// first installed one. ponytail: None on a Windows without any of these fonts.
pub fn font_for(text: &str) -> Option<(Vec<u8>, u32)> {
    let mut first = None;
    for (_, index, data) in load(&CANDIDATES) {
        if let Ok(face) = Face::parse(&data, index) {
            if text.chars().all(|c| c.is_whitespace() || face.glyph_index(c).is_some()) { return Some((data, index)); }
        }
        first.get_or_insert((data, index));
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::FontFamily;

    #[test]
    fn every_family_starts_with_figtree_and_falls_back() {
        let f = definitions(false);
        for (family, first) in [(FontFamily::Proportional, "Figtree-Medium"), (FontFamily::Name(BOLD.into()), "Figtree-SemiBold"),
            (FontFamily::Name(HEAVY.into()), "Figtree-ExtraBold")] {
            let list = &f.families[&family];
            assert_eq!(list[0], first);
            assert!(list.len() > 1, "egui's own fonts must follow for missing glyphs");
            assert!(list.iter().all(|n| f.font_data.contains_key(n)));
        }
    }

    #[cfg(windows)]
    #[test]
    fn every_family_ends_with_windows_cjk_fonts() {
        let f = definitions(true);
        for list in f.families.values() { assert!(list.iter().any(|n| n == "malgun.ttf"), "{list:?}"); }
    }
}
