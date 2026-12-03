//! CJK text: egui's bundled fonts have no CJK glyphs, so use fonts Windows already ships.
use ttf_parser::Face;

/// Installed CJK fonts, best first: (file, face index in a .ttc).
const CANDIDATES: [(&str, u32); 4] = [("msyh.ttc", 0), ("YuGothM.ttc", 0), ("malgun.ttf", 0), ("simsun.ttc", 0)];

fn load() -> impl Iterator<Item = (&'static str, u32, Vec<u8>)> {
    let dir = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:/Windows".into())).join("Fonts");
    CANDIDATES.into_iter().filter_map(move |(f, i)| Some((f, i, std::fs::read(dir.join(f)).ok()?)))
}

/// Adds every installed CJK font after the defaults, so Latin text is unchanged.
pub fn install(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for (name, index, data) in load() {
        let mut d = egui::FontData::from_owned(data);
        d.index = index;
        fonts.font_data.insert(name.into(), d.into());
        for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(fam).or_default().push(name.into());
        }
    }
    ctx.set_fonts(fonts);
}

/// One installed font that has every glyph of `text` (ffmpeg's drawtext takes a single file), else the
/// first installed one. ponytail: None on a Windows without any of these fonts.
pub fn font_for(text: &str) -> Option<(Vec<u8>, u32)> {
    let mut first = None;
    for (_, index, data) in load() {
        if let Ok(face) = Face::parse(&data, index) {
            if text.chars().all(|c| c.is_whitespace() || face.glyph_index(c).is_some()) { return Some((data, index)); }
        }
        first.get_or_insert((data, index));
    }
    first
}
