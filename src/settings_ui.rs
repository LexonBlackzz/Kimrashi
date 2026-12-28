//! The settings panel: docked beside the notes, so that a change shows at once.

use crate::chrome::{Panel, BAR_HEIGHT, SEEK_HEIGHT};
use crate::chrome::Message;
use crate::icons::Icon;
use crate::settings::{EffectsPreset, Graphics, KeyboardSide, Settings, StatsMode, ViewMode};
use crate::theme::{colors, colors_from_png, random_colors, random_from_png, NotePalette, UiTheme, MAX_CUSTOM, RAINBOW_SIZES};
use crate::widgets::{self, bold, button, dropdown, heavy, icon_button, regular, switch, Kind, Stepper, HEIGHT};
use crate::{AppState, PlayerCommand, SYNTH_LIMIT_OFF};
use eframe::egui::{self, pos2, vec2, Align, Frame, Key, Layout, Margin, Rect, RichText, Sense, Ui, UiBuilder, WidgetInfo, WidgetType};
use std::ops::RangeInclusive;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SettingsTab { Look, Effects, Sound, Loading, Speed }

const TABS: [(SettingsTab, &str); 5] = [(SettingsTab::Look, "Look"), (SettingsTab::Effects, "Effects"), (SettingsTab::Sound, "Sound"),
    (SettingsTab::Loading, "Loading"), (SettingsTab::Speed, "Speed")];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Row {
    View, Keyboard, FarSpeed, Fade, FarWidth, Direction, Shading, KeyWidth, HideCovered, ExactRows, Palette, Theme, Stats, SynthTiming,
    Presets, Glow, GlowIntensity, GlowFade, GlowSpread, GlowTail, GlowReach, GlowGlass, GlowOnKeys, Bar, BarHeight, BarSpeed, BarBrightness, BarSingle,
    Confetti, ConfettiAmount, ConfettiSize, ConfettiGravity, ConfettiLife, ConfettiRainbow,
    Device, Skip, Stacks, Gap, SynthLimit, Batch, Direct, LongData,
    Velocity, Repeats, FlpQuick, Details, Updates, Vsync, Graphics, Fps, MostNotes, Log, Benchmark,
}

pub struct Info {
    pub row: Row,
    pub tab: SettingsTab,
    pub card: &'static str,
    pub name: &'static str,
    /// Written under it.
    pub help: &'static str,
    /// What the search finds it by besides.
    pub words: &'static str,
    /// Shown when hovering, where there is more to say.
    pub more: &'static str,
}

const fn row(row: Row, tab: SettingsTab, card: &'static str, name: &'static str, help: &'static str, words: &'static str, more: &'static str) -> Info {
    Info { row, tab, card, name, help, words, more }
}

/// Every setting, by tab and card, in the order shown.
pub const ROWS: &[Info] = {
    use SettingsTab::*;
    &[
        row(Row::View, Look, "View", "View", "", "vertical horizontal parallax perspective blocks 3d velocity matrix", ""),
        row(Row::Keyboard, Look, "View", "Keyboard", "Which side the notes run to.", "left right show hide", "Hide the keyboard and the notes run to that edge."),
        row(Row::FarSpeed, Look, "View", "Far speed", "The farthest track's speed, compared to the nearest.", "parallax", ""),
        row(Row::Fade, Look, "View", "Fade", "How long a cell takes to go dark.", "matrix", "After its last note ends. 0: at once."),
        row(Row::FarWidth, Look, "View", "Far width", "How wide the far edge is, compared to the keyboard.", "perspective blocks", ""),
        row(Row::Direction, Look, "Notes", "Direction", "", "fall rise notes", ""),
        row(Row::Shading, Look, "Notes", "Shading", "", "shaded flat pfa piano from above", "PFA: Piano From Above's notes and keyboard."),
        row(Row::KeyWidth, Look, "Notes", "Key width", "", "layout even piano keys sharps", "Even: every key the same width. Piano: like the keys, sharps narrower and drawn over the naturals."),
        row(Row::HideCovered, Look, "Notes", "Hide covered notes", "Only draws what you can see on each key.", "overlaps flatten",
            "Keeps the newest note on top of each key, and shows an older one again when it ends. Borders only mark real starts and ends. Off draws every note."),
        row(Row::ExactRows, Look, "Notes", "Exact PFA rows", "Leaves out notes shorter than half a pixel, as Piano From Above does.", "short notes half pixel rounding",
            "Notes snap to whole pixel rows either way, newest on top. Off, every note keeps at least one row."),
        row(Row::Palette, Look, "Note colours", "Palette", "", "note palette colors rainbow steps golden fixed list pitch custom png image random randomize", ""),
        row(Row::Theme, Look, "Interface", "Theme", "", "colors dark light midnight forest rose interface", ""),
        row(Row::Stats, Look, "Interface", "Stats", "", "overlay notes count compact detailed", "Compact: notes, notes per second, polyphony and FPS."),
        row(Row::SynthTiming, Look, "Interface", "Synth, player and SVMS timing", "More numbers in the detailed stats.", "stats overlay", ""),

        row(Row::Presets, Effects, "Presets", "Presets", "A starting point; adjust it below.",
            "effects off subtle sapphire neon party key glow light bloom rainbow bar confetti particles", "Off keeps what is set below."),
        row(Row::Glow, Effects, "Key glow", "Key glow", "Keys light up and shine into the notes.", "effects light bloom sapphire", ""),
        row(Row::GlowIntensity, Effects, "Key glow", "Intensity", "", "light", ""),
        row(Row::GlowFade, Effects, "Key glow", "Fade time", "", "decay light", "How long the light takes to fade after a key is let go."),
        row(Row::GlowSpread, Effects, "Key glow", "Spread", "", "light", "How far the light spills sideways."),
        row(Row::GlowTail, Effects, "Key glow", "Tail", "", "light sapphire", "Wider, fainter glows around the light, as in Sapphire. 0: one soft glow."),
        row(Row::GlowReach, Effects, "Key glow", "Reach", "", "light", "How far up the light rises, as a part of the note area."),
        row(Row::GlowGlass, Effects, "Key glow", "Glass keys", "Dark keys, lit from inside in their notes' colours.", "frosted", ""),
        row(Row::GlowOnKeys, Effects, "Key glow", "On the keys", "", "light", "How strongly the light colours the keys themselves."),
        row(Row::Bar, Effects, "Rainbow bar", "Rainbow bar", "A moving rainbow above the keys.", "effects", "It flares where keys are hit."),
        row(Row::BarHeight, Effects, "Rainbow bar", "Height", "", "", "As a part of the keys' height."),
        row(Row::BarSpeed, Effects, "Rainbow bar", "Speed", "", "", "In turns per second. Below 0: the other way. 0: still."),
        row(Row::BarBrightness, Effects, "Rainbow bar", "Brightness", "", "rest", "While no key is hit; hits flare it toward white."),
        row(Row::BarSingle, Effects, "Rainbow bar", "One colour", "", "single color", "One colour instead of the moving rainbow."),
        row(Row::Confetti, Effects, "Confetti", "Confetti", "Keys throw paper when a note starts.", "effects particles", ""),
        row(Row::ConfettiAmount, Effects, "Confetti", "Amount", "", "", "Pieces for each note."),
        row(Row::ConfettiSize, Effects, "Confetti", "Size", "", "", "A piece's length, as a part of the note area's height."),
        row(Row::ConfettiGravity, Effects, "Confetti", "Gravity", "", "", "How hard pieces are pulled back down. 0: they float."),
        row(Row::ConfettiLife, Effects, "Confetti", "Life", "", "", "How long a piece lasts."),
        row(Row::ConfettiRainbow, Effects, "Confetti", "Rainbow colours", "", "colors", "Random bright colours instead of the note's."),

        row(Row::Device, Sound, "Output", "Device", "", "output midi device synth", ""),
        row(Row::Skip, Sound, "Output", "Skip notes when the synth falls behind", "Keeps playback in time. Turn it off to stress-test a synth.", "lag",
            "Quick repeats of a key are merged while the synth can't keep up. Off, every note is sent, and Lag in the stats shows how far behind it is."),
        row(Row::Stacks, Sound, "Fewer notes for the synth", "Collapse stacks", "Quick repeats of one key join the note that is already sounding.", "overlapping notes voices",
            "The note ends when the last of them does. Like a limit that follows the song's density, so there is nothing to change between dense and light parts."),
        row(Row::Gap, Sound, "Fewer notes for the synth", "Shortest gap", "Time between two strikes of one key. Longer is lighter on the synth.", "collapse stacks", ""),
        row(Row::SynthLimit, Sound, "Fewer notes for the synth", "Synth limit", "Most notes a second sent to the synth.", "notes per second nps",
            "Beyond it, quick repeats of a key are merged into the note already sounding."),
        row(Row::Batch, Sound, "Advanced", "Batch API for SVMS", "Sends each tick in one call instead of one per message.", "submit supervirtualmidisynth send_short_batch",
            "SuperVirtualMIDISynth only. Compare ns/msg in the stats with it on and off."),
        row(Row::Direct, Sound, "Advanced", "Direct event pages for SVMS", "Skips the synth's queue. Less work per note.", "submit supervirtualmidisynth ring",
            "Only for SuperVirtualMIDISynth builds that have it. Falls back by itself when the synth's settings can't take it (minimum note length, note-on coalescing, shards)."),
        row(Row::LongData, Sound, "Advanced", "Long data for KDMAPI", "For synths that read long messages as a stream, like OmniMIDI.", "submit batch running status sysex",
            "Sends each slice as one stream of MIDI bytes through SendDirectLongData. Other synths may ignore it. Not used with SVMS; it has the batch API."),

        row(Row::Velocity, Loading, "Opening files", "Velocity precision", "Fewer levels take less memory. For files opened from now on.", "levels exact single",
            "Exact keeps every velocity; single plays every note at full velocity."),
        row(Row::Repeats, Loading, "Opening files", "Read every repeated track", "Exact, but a huge file can take hours.", "repeats xz",
            "A track repeated thousands of times (in xz) is read a few times and the rest counted, if the sizes add up to whole copies. This reads every copy."),
        row(Row::FlpQuick, Loading, "Opening files", "Play FL projects while loading", "Starts with the first 45 seconds.", "fl studio project flp quick start",
            "The whole song takes over at the same place. If the beginning runs out first, playback waits."),
        row(Row::Details, Loading, "Opening files", "Show details while loading", "", "stats window", "Hovering the progress bar shows them too."),
        row(Row::Updates, Loading, "Updates", "Check on startup", "Asks GitHub once a day. Nothing else is sent.", "updates check release version", ""),

        row(Row::Vsync, Speed, "Drawing", "Sync to display", "Takes effect after a restart.", "vsync refresh rate hz", ""),
        row(Row::Graphics, Speed, "Drawing", "Graphics", "Takes effect after a restart.", "directx 12 dx12 vulkan renderer gpu",
            "Vulkan is a little faster, but some NVIDIA drivers freeze while the window is resized."),
        row(Row::Fps, Speed, "Drawing", "FPS limit", "", "frame rate cap", ""),
        row(Row::MostNotes, Speed, "Drawing", "Most notes drawn at once", "Drops the oldest first. Vertical and Horizontal don't need it.", "instance limit max", ""),
        row(Row::Log, Speed, "Measuring", "Write stats to a file", "One row a second, in a folder next to the player.", "log csv",
            "Messages per second, ns per message, busy %, worst batch, lag, polyphony and more. With SVMS, every audio callback too, in a file ending in _svms.csv."),
        row(Row::Benchmark, Speed, "Measuring", "Benchmark", "Takes about 1.5 minutes. Close other programs first.", "score run",
            "Times loading and playback on made-up data and scores it. Pause playback first."),
    ]
};

/// The settings a search finds.
pub fn found(query: &str) -> Vec<&'static Info> {
    let query = query.trim().to_lowercase();
    ROWS.iter().filter(|i| [i.name, i.help, i.card, i.words].iter().any(|s| s.to_lowercase().contains(&query))).collect()
}

/// Whether the row shows: a view's own settings only with that view, an effect's only while it is on.
pub fn applies(row: Row, c: &Settings) -> bool {
    use Row::*;
    let vertical = c.view == ViewMode::Vertical;
    match row {
        Keyboard => c.view == ViewMode::Horizontal,
        FarSpeed => c.view == ViewMode::Parallax,
        Fade => c.view == ViewMode::Matrix,
        FarWidth => matches!(c.view, ViewMode::Perspective | ViewMode::Blocks),
        Direction | Glow | Bar | Confetti => vertical,
        GlowIntensity | GlowFade | GlowSpread | GlowTail | GlowReach | GlowGlass | GlowOnKeys => vertical && c.glow,
        BarHeight | BarSpeed | BarBrightness | BarSingle => vertical && c.glow_bar,
        ConfettiAmount | ConfettiSize | ConfettiGravity | ConfettiLife | ConfettiRainbow => vertical && c.confetti,
        Graphics => cfg!(windows),
        _ => true,
    }
}

/// Whether the row can be changed; greyed out otherwise.
pub fn enabled(row: Row, c: &Settings) -> bool {
    match row {
        Row::Gap => c.collapse_stacks,
        Row::SynthTiming => c.stats == StatsMode::Detailed,
        _ => true,
    }
}

/// Whether the row is its card's title: the switch of an effect.
fn heads_card(row: Row) -> bool { matches!(row, Row::Glow | Row::Bar | Row::Confetti) }

pub const WIDTH: f32 = 372.0;

/// Whether the panel lies over the notes: beside them it would leave too little.
pub fn over_notes(window_width: f32) -> bool { window_width < 900.0 }

/// Name and explanation on the left, a control on the right. `size`: of one made of several parts, which lie from left to right.
pub fn line<R>(ui: &mut Ui, i: &Info, size: Option<egui::Vec2>, control: impl FnOnce(&mut Ui) -> R) -> R {
    let c = colors(ui.ctx());
    let room = ui.available_rect_before_wrap();
    let top = Rect::from_min_size(room.min, vec2(room.width(), HEIGHT));
    let builder = UiBuilder::new().id_salt(i.name);
    let mut right = ui.new_child(match size {
        Some(s) => builder.max_rect(egui::Align2::RIGHT_CENTER.align_size_within_rect(s, top)).layout(Layout::left_to_right(Align::Min)),
        None => builder.max_rect(top).layout(Layout::right_to_left(Align::Center)),
    });
    let out = control(&mut right);
    let used = right.min_rect();
    let left = used.left().min(top.right());
    let font = if heads_card(i.row) { heavy(16.0) } else { regular(15.0) };
    let name = ui.painter().layout(i.name.to_owned(), font, c.text, (left - top.left() - 10.0).max(60.0));
    let (rect, r) = ui.allocate_exact_size(vec2(room.width(), name.size().y.max(HEIGHT)), Sense::hover());
    ui.painter().galley(pos2(rect.left(), rect.center().y - name.size().y / 2.0), name, c.text);
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Label, true, i.name));
    let mut said = r;
    if !i.help.is_empty() {
        ui.add_space(if rect.height() > HEIGHT { 0.0 } else if used.height() > 28.0 { -1.0 } else { -6.0 });
        said |= ui.label(RichText::new(i.help).font(regular(13.0)).color(c.quiet));
    }
    if !i.more.is_empty() { said.on_hover_text(i.more); }
    out
}

fn on(ui: &mut Ui, i: &Info, value: &mut bool) -> bool { line(ui, i, None, |ui| switch(ui, value, i.name).changed()) }

fn pick<T: PartialEq + Copy>(ui: &mut Ui, i: &Info, value: &mut T, options: &[(T, &str)]) {
    let width = widgets::segments_width(ui, options);
    line(ui, i, Some(vec2(width, widgets::SEGMENTS)), |ui| widgets::segments(ui, value, options));
}

/// One of a list, by its place in it.
fn choose<T: PartialEq + Copy>(ui: &mut Ui, i: &Info, value: &mut T, options: &[(T, &str)]) {
    let names: Vec<&str> = options.iter().map(|o| o.1).collect();
    let now = options.iter().position(|o| o.0 == *value).unwrap_or(usize::MAX);
    if let Some(k) = line(ui, i, None, |ui| dropdown(ui, i.name, now, &names, 150.0)) { *value = options[k].0; }
}

fn slider_line(ui: &mut Ui, i: &Info, value: &mut f64, range: RangeInclusive<f64>, log: bool, show: &dyn Fn(f64) -> String) -> egui::Response {
    let width = widgets::SLIDER_LABEL + ui.spacing().slider_width;
    line(ui, i, Some(vec2(width, 24.0)), |ui| widgets::slider(ui, value, range, log, i.name, show))
}

/// A number on a slider, kept to `decimals` places.
fn num(ui: &mut Ui, i: &Info, value: &mut f32, range: RangeInclusive<f64>, decimals: usize, unit: &str) {
    let mut v = *value as f64;
    let show = |v: f64| format!("{v:.decimals$}{unit}");
    if slider_line(ui, i, &mut v, range, false, &show).changed() {
        let ten = 10f64.powi(decimals as i32);
        *value = ((v * ten).round() / ten) as f32;
    }
}

/// FPS limits go in tens from 30 up; below that there is none.
fn fps_step(v: f64, up: bool) -> f64 {
    let next = if up { (v / 10.0).floor() + 1.0 } else { (v / 10.0).ceil() - 1.0 } * 10.0;
    if next >= 30.0 { next } else if up { 30.0 } else { 0.0 }
}

fn notes_step(v: f64, up: bool) -> f64 { (if up { (v / 1e5).floor() + 1.0 } else { (v / 1e5).ceil() - 1.0 }).max(0.0) * 1e5 }

/// The views as little pictures, on a ground of 80 by 46.
fn view_picture(view: ViewMode) -> &'static [&'static [(f32, f32)]] {
    macro_rules! blocks { ($($x:literal $y:literal $w:literal $h:literal),*) => { &[$(&[($x, $y), ($x + $w, $y), ($x + $w, $y + $h), ($x, $y + $h)]),*] } }
    match view {
        ViewMode::Vertical => blocks!(14.0 6.0 6.0 16.0, 30.0 14.0 6.0 12.0, 46.0 4.0 6.0 12.0, 62.0 12.0 6.0 14.0, 6.0 32.0 68.0 8.0),
        ViewMode::Horizontal => blocks!(6.0 6.0 8.0 34.0, 22.0 9.0 18.0 5.0, 34.0 19.0 26.0 5.0, 24.0 29.0 14.0 5.0, 50.0 32.0 20.0 5.0),
        ViewMode::Parallax => blocks!(39.0 4.0 2.0 38.0, 6.0 9.0 20.0 7.0, 46.0 21.0 24.0 5.0, 14.0 32.0 12.0 3.0, 48.0 33.0 16.0 3.0),
        ViewMode::Perspective => &[&[(30.0, 6.0), (50.0, 6.0), (74.0, 40.0), (6.0, 40.0)]],
        ViewMode::Blocks => &[&[(12.0, 20.0), (18.0, 16.0), (28.0, 16.0), (28.0, 34.0), (22.0, 38.0), (12.0, 38.0)],
            &[(36.0, 10.0), (41.0, 7.0), (49.0, 7.0), (49.0, 23.0), (44.0, 26.0), (36.0, 26.0)],
            &[(56.0, 24.0), (62.0, 20.0), (72.0, 20.0), (72.0, 34.0), (66.0, 38.0), (56.0, 38.0)]],
        ViewMode::Matrix => blocks!(8.0 8.0 8.0 6.0, 20.0 26.0 8.0 6.0, 32.0 17.0 8.0 6.0, 44.0 8.0 8.0 6.0, 44.0 26.0 8.0 6.0, 56.0 17.0 8.0 6.0, 20.0 8.0 8.0 6.0, 64.0 34.0 8.0 6.0),
    }
}

fn views(ui: &mut Ui, view: &mut ViewMode) {
    let all = [(ViewMode::Vertical, "Vertical", ""), (ViewMode::Horizontal, "Horizontal", ""),
        (ViewMode::Parallax, "Parallax", "No keyboard: notes cross a line in the middle, every track at its own speed"),
        (ViewMode::Perspective, "Perspective", "The vertical view at an angle: far notes small at the top"),
        (ViewMode::Blocks, "Blocks", "Perspective in 3D: notes are blocks, black keys stand up"),
        (ViewMode::Matrix, "Matrix", "Keys across, velocity up, a cell lit while a note sounds on it")];
    let gap = 7.0;
    let width = (ui.available_width() - 2.0 * gap) / 3.0;
    for (k, three) in all.chunks(3).enumerate() {
        if k > 0 { ui.add_space(gap - 3.0); }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for &(v, name, about) in three {
                let r = widgets::tile(ui, width, name, *view == v, view_picture(v));
                if r.clicked() { *view = v; }
                if !about.is_empty() { r.on_hover_text(about); }
            }
        });
    }
}

fn swatch(ui: &mut Ui, rgb: &mut [u8; 3]) {
    ui.spacing_mut().interact_size = vec2(26.0, 24.0);
    ui.color_edit_button_srgb(rgb);
}

/// What is open at the right, beside the notes or over them (always over them when `watching`).
fn side_panel(ctx: &egui::Context, id: &'static str, watching: bool, add: impl FnOnce(&mut Ui)) {
    let frame = Frame::new().fill(colors(ctx).bg).inner_margin(Margin { left: 12, right: 6, top: 10, bottom: 0 });
    if watching || over_notes(ctx.screen_rect().width()) {
        // (the bars over the notes take no room of their own)
        let all = ctx.available_rect();
        let room = if watching { Rect::from_min_max(all.min + vec2(0.0, BAR_HEIGHT), all.max - vec2(0.0, SEEK_HEIGHT)) } else { all };
        let room = room.with_min_x((room.right() - WIDTH).max(room.left()));
        egui::Area::new(egui::Id::new(id)).fixed_pos(room.min).constrain(false).show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_min_size(room.size() - frame.inner_margin.sum());
                ui.set_max_size(room.size() - frame.inner_margin.sum());
                add(ui);
            });
        });
    } else {
        egui::SidePanel::right(id).exact_width(WIDTH).resizable(false).show_separator_line(false).frame(frame).show(ctx, add);
    }
}

impl AppState {
    /// Opens this panel, instead of the other if that is open, or closes it.
    pub(crate) fn toggle_panel(&mut self, which: Panel) {
        let was = self.panel;
        self.panel = if was == which { Panel::Closed } else { which };
        if was == Panel::Settings { self.save_settings(); }
        self.queue_view = Default::default();
    }

    /// Before the notes, which get what room is left.
    pub(crate) fn panels(&mut self, ctx: &egui::Context) {
        for (key, which) in [(Key::Comma, Panel::Settings), (Key::L, Panel::Queue)] {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, key)) { self.toggle_panel(which); }
        }
        let watching = self.watch.on;
        match self.panel {
            Panel::Closed => {}
            Panel::Settings => side_panel(ctx, "settings", watching, |ui| self.settings(ui)),
            Panel::Queue => side_panel(ctx, "queue", watching, |ui| self.queue_list(ui)),
        }
    }

    fn settings(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing = vec2(8.0, 3.0);
        ui.spacing_mut().slider_width = 104.0;
        let width = ui.available_width() - 6.0;
        widgets::text_field(ui, &mut self.settings_search, "Search settings", Some(Icon::Search), width);
        ui.add_space(6.0);
        let searching = !self.settings_search.trim().is_empty();
        if !searching {
            widgets::tabs(ui, &mut self.settings_tab, &TABS);
            ui.add_space(6.0);
        }
        // (as they were when this frame began: a row that a click takes away goes with the next one)
        let shown: Vec<&Info> = if searching { found(&self.settings_search) } else { ROWS.iter().filter(|i| i.tab == self.settings_tab).collect() }
            .into_iter().filter(|i| applies(i.row, &self.cfg)).collect();
        let place = if searching { "search" } else { TABS.iter().find(|t| t.0 == self.settings_tab).unwrap().1 };
        egui::ScrollArea::vertical().id_salt(place).auto_shrink(false).show(ui, |ui| {
            ui.set_width(width);
            if shown.is_empty() { ui.label(RichText::new("No settings match.").color(colors(ui.ctx()).quiet)); }
            for rows in shown.chunk_by(|a, b| (a.tab, a.card) == (b.tab, b.card)) {
                let first = rows[0];
                if searching && shown.iter().find(|i| i.tab == first.tab).is_some_and(|i| i.row == first.row) {
                    let tab = TABS.iter().find(|t| t.0 == first.tab).unwrap().1;
                    ui.label(RichText::new(tab).font(bold(14.0)).color(colors(ui.ctx()).quiet));
                    ui.add_space(2.0);
                }
                widgets::card(ui, (!heads_card(first.row)).then_some(first.card), |ui| {
                    for (k, i) in rows.iter().enumerate() {
                        if k > 0 { ui.add_space(5.0); }
                        ui.add_enabled_ui(enabled(i.row, &self.cfg), |ui| self.row(ui, i));
                    }
                });
                ui.add_space(9.0);
            }
        });
    }

    fn row(&mut self, ui: &mut Ui, i: &Info) {
        let c = &mut self.cfg;
        let send = |command| { let _ = self.cmd_tx.send(command); };
        match i.row {
            Row::View => views(ui, &mut c.view),
            Row::Keyboard => {
                pick(ui, i, &mut c.keyboard_side, &[(KeyboardSide::Left, "Left"), (KeyboardSide::Right, "Right")]);
                on(ui, &Info { name: "Show the keyboard", help: "", ..*i }, &mut c.horizontal_keyboard);
            }
            Row::FarSpeed => {
                // Applied when the mouse lets go: every change rebuilds all the layers.
                let id = egui::Id::new("parallax_far_drag");
                let mut far = ui.data(|d| d.get_temp::<f32>(id)).unwrap_or(c.parallax_far) as f64;
                let r = slider_line(ui, i, &mut far, 0.1..=1.0, false, &|v| format!("{v:.2}×"));
                let far = (far * 100.0).round() as f32 / 100.0;
                if r.is_pointer_button_down_on() {
                    ui.data_mut(|d| d.insert_temp(id, far));
                } else if ui.data_mut(|d| d.remove_temp::<f32>(id)).is_some() || r.changed() {
                    c.parallax_far = far;
                }
            }
            Row::Fade => num(ui, i, &mut c.matrix_fade, 0.0..=2.0, 2, " s"),
            Row::FarWidth => num(ui, i, &mut c.perspective_far, 0.1..=0.9, 2, "×"),
            Row::Direction => pick(ui, i, &mut c.notes_rise, &[(false, "Fall"), (true, "Rise")]),
            Row::Shading => {
                let mut style = if c.pfa_style { 2 } else { c.flat_notes as u8 };
                let was = style;
                pick(ui, i, &mut style, &[(0, "Shaded"), (1, "Flat"), (2, "PFA")]);
                if style != was { (c.pfa_style, c.flat_notes) = (style == 2, style == 1); }
            }
            Row::KeyWidth => pick(ui, i, &mut c.piano_layout, &[(false, "Even"), (true, "Piano")]),
            Row::HideCovered => { on(ui, i, &mut c.collapse_overlaps); }
            Row::ExactRows => { on(ui, i, &mut c.pfa_exact_rows); }
            Row::Palette => {
                choose(ui, i, &mut c.note_palette, &NotePalette::ALL);
                if c.note_palette == NotePalette::Rainbow {
                    let names = RAINBOW_SIZES.map(|n| n.to_string());
                    let sizes: Vec<(usize, &str)> = RAINBOW_SIZES.into_iter().zip(names.iter().map(String::as_str)).collect();
                    choose(ui, &Info { name: "Steps", ..*i }, &mut c.rainbow_size, &sizes);
                }
                if c.note_palette == NotePalette::Custom {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                        for rgb in c.custom_colors.iter_mut() { swatch(ui, rgb); }
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if button(ui, None, "From image", Kind::Normal).on_hover_text("Use the colours of a PNG, in reading order").clicked() {
                            if let Some(path) = rfd::FileDialog::new().add_filter("PNG image", &["png"]).pick_file() {
                                match std::fs::read(&path).map_err(|e| e.to_string()).and_then(|b| colors_from_png(&b, MAX_CUSTOM)) {
                                    Ok(colors) => (c.custom_colors, c.palette_image) = (colors, path.to_string_lossy().into_owned()),
                                    Err(e) => self.message = Some(Message { text: format!("Couldn't read palette: {e}"), damaged: false }),
                                }
                            }
                        }
                        if button(ui, None, "Random", Kind::Normal).on_hover_text("Random colours from that image, or any without one").clicked() {
                            let n = c.custom_colors.len().max(1);
                            c.custom_colors = random_from_png(&c.palette_image, n).unwrap_or_else(|| random_colors(n));
                        }
                        let count = c.custom_colors.len();
                        ui.add_enabled_ui(count > 1, |ui| if icon_button(ui, Icon::Minus, "Remove the last colour", Kind::Normal, false).on_hover_text("Remove the last colour").clicked() { c.custom_colors.pop(); });
                        ui.add_enabled_ui(count < MAX_CUSTOM, |ui| if icon_button(ui, Icon::Plus, "Add a colour", Kind::Normal, false).on_hover_text("Add a colour").clicked() {
                            c.custom_colors.push(random_colors(1)[0]);
                        });
                    });
                }
            }
            Row::Theme => choose(ui, i, &mut c.ui_theme, &UiTheme::ALL),
            Row::Stats => pick(ui, i, &mut c.stats, &[(StatsMode::Count, "Notes"), (StatsMode::Compact, "Compact"), (StatsMode::Detailed, "Detailed")]),
            Row::SynthTiming => { on(ui, i, &mut c.synth_stats); }

            Row::Presets if c.view != ViewMode::Vertical => {
                ui.label("Effects show in the Vertical view.");
                ui.add_space(6.0);
                if button(ui, None, "Switch to Vertical", Kind::Normal).clicked() { c.view = ViewMode::Vertical; }
            }
            Row::Presets => {
                let was = c.effects_preset();
                let mut now = was;
                widgets::segments(ui, &mut now, &EffectsPreset::ALL.map(|p| (Some(p), p.name())));
                ui.label(RichText::new(i.help).font(regular(13.0)).color(colors(ui.ctx()).quiet)).on_hover_text(i.more);
                if let Some(p) = now.filter(|_| now != was) { c.apply_effects(p); }
            }
            Row::Glow => { on(ui, i, &mut c.glow); }
            Row::GlowIntensity => num(ui, i, &mut c.glow_intensity, 0.0..=3.0, 2, ""),
            Row::GlowFade => num(ui, i, &mut c.glow_decay, 0.05..=2.0, 2, " s"),
            Row::GlowSpread => num(ui, i, &mut c.glow_spread, 0.5..=8.0, 1, " keys"),
            Row::GlowTail => num(ui, i, &mut c.glow_tail, 0.0..=0.9, 2, ""),
            Row::GlowReach => num(ui, i, &mut c.glow_reach, 0.02..=1.0, 2, ""),
            Row::GlowGlass => { on(ui, i, &mut c.glow_glass); }
            Row::GlowOnKeys => num(ui, i, &mut c.glow_on_keys, 0.0..=1.0, 2, ""),
            Row::Bar => { on(ui, i, &mut c.glow_bar); }
            Row::BarHeight => num(ui, i, &mut c.glow_bar_height, 0.02..=0.5, 2, ""),
            Row::BarSpeed => num(ui, i, &mut c.glow_bar_speed, -1.0..=1.0, 2, ""),
            Row::BarBrightness => num(ui, i, &mut c.glow_bar_rest, 0.0..=1.0, 2, ""),
            Row::BarSingle => line(ui, i, None, |ui| {
                switch(ui, &mut c.glow_bar_single, i.name);
                if c.glow_bar_single { swatch(ui, &mut c.glow_bar_color); }
            }),
            Row::Confetti => { on(ui, i, &mut c.confetti); }
            Row::ConfettiAmount => {
                let mut n = c.confetti_amount as f32;
                num(ui, i, &mut n, 1.0..=40.0, 0, "");
                c.confetti_amount = n as u32;
            }
            Row::ConfettiSize => num(ui, i, &mut c.confetti_size, 0.005..=0.05, 3, ""),
            Row::ConfettiGravity => num(ui, i, &mut c.confetti_gravity, 0.0..=5.0, 2, ""),
            Row::ConfettiLife => num(ui, i, &mut c.confetti_life, 0.2..=5.0, 1, " s"),
            Row::ConfettiRainbow => { on(ui, i, &mut c.confetti_rainbow); }

            Row::Device => {
                let names: Vec<&str> = if self.outputs.is_empty() { vec!["No MIDI output"] } else { self.outputs.iter().map(|o| o.1.as_str()).collect() };
                let picked = line(ui, i, None, |ui| dropdown(ui, i.name, self.output_idx, &names, 230.0));
                if let Some(k) = picked.filter(|&k| k != self.output_idx && k < self.outputs.len()) {
                    self.output_idx = k;
                    send(PlayerCommand::SetOutput(self.outputs[k].0.clone()));
                }
            }
            Row::Skip => if on(ui, i, &mut c.skip_notes) { send(PlayerCommand::SetSkipping(c.skip_notes)); },
            Row::Stacks => if on(ui, i, &mut c.collapse_stacks) { send(PlayerCommand::SetCollapse(c.collapse_us())); },
            Row::Gap => {
                let mut ms = c.collapse_ms as f64;
                let show = |v: f64| format!("{} ms", (v * 100.0).round() / 100.0);
                let s = Stepper { name: i.name, range: 0.1..=100.0, next: widgets::round_step, show: &show, reset: Some(1.0), width: 66.0 };
                if line(ui, i, None, |ui| widgets::stepper(ui, &mut ms, &s)).changed() {
                    c.collapse_ms = ms as f32;
                    send(PlayerCommand::SetCollapse(c.collapse_us()));
                }
            }
            Row::SynthLimit => {
                let mut limit = c.synth_limit;
                let show = |v: f64| match v {
                    v if v >= SYNTH_LIMIT_OFF => "Off".to_owned(),
                    v if v >= 1e6 => format!("{:.1}M/s", v / 1e6),
                    v => format!("{:.0}k/s", v / 1e3),
                };
                if slider_line(ui, i, &mut limit, 1_000.0..=SYNTH_LIMIT_OFF, true, &show).changed() {
                    c.synth_limit = limit;
                    send(PlayerCommand::SetSynthLimit(if c.synth_limit >= SYNTH_LIMIT_OFF { 0 } else { c.synth_limit as u32 }));
                }
            }
            Row::Batch => if on(ui, i, &mut c.svms_batch) { send(PlayerCommand::SetSvmsBatch(c.svms_batch)); },
            Row::Direct => if on(ui, i, &mut c.svms_direct) { send(PlayerCommand::SetSvmsDirect(c.svms_direct)); },
            Row::LongData => if on(ui, i, &mut c.long_data) { send(PlayerCommand::SetLongData(c.long_data)); },

            Row::Velocity => {
                let mut n = c.velocity_levels as f64;
                let show = |v: f64| match v.round() as u8 { 127 => "Exact".to_owned(), 1 => "Single".to_owned(), n => format!("{n} levels") };
                if slider_line(ui, i, &mut n, 1.0..=127.0, false, &show).changed() { c.velocity_levels = n.round() as u8; }
            }
            Row::Repeats => { on(ui, i, &mut c.verify_repeats); }
            Row::FlpQuick => { on(ui, i, &mut c.flp_quick_start); }
            Row::Details => { on(ui, i, &mut c.loading_details); }
            Row::Updates => self.updater.settings(ui, i),

            Row::Vsync => line(ui, i, None, |ui| {
                switch(ui, &mut c.vsync, i.name);
                if let Some(hz) = self.refresh_rate_hz { ui.label(RichText::new(format!("{hz:.0} Hz")).font(regular(14.0)).color(colors(ui.ctx()).quiet)); }
            }),
            Row::Graphics => pick(ui, i, &mut c.graphics, &[(Graphics::DirectX12, "DirectX 12"), (Graphics::Vulkan, "Vulkan")]),
            Row::Fps => {
                let mut v = c.fps_limit as f64;
                let show = |v: f64| if v < 1.0 { "Unlimited".to_owned() } else { format!("{v:.0}") };
                let s = Stepper { name: i.name, range: 0.0..=1000.0, next: fps_step, show: &show, reset: Some(0.0), width: 82.0 };
                if line(ui, i, None, |ui| widgets::stepper(ui, &mut v, &s)).changed() { c.fps_limit = v as u32; }
            }
            Row::MostNotes => {
                let mut v = c.max_instances as f64;
                let show = |v: f64| if v < 1.0 { "No limit".to_owned() } else { format!("{v:.0}") };
                let s = Stepper { name: i.name, range: 0.0..=1e7, next: notes_step, show: &show, reset: None, width: 82.0 };
                if line(ui, i, None, |ui| widgets::stepper(ui, &mut v, &s)).changed() { c.max_instances = v as usize; }
            }
            Row::Log => {
                if on(ui, i, &mut self.log_stats) { send(PlayerCommand::SetStatsLog(self.log_stats)); }
                if let Some(path) = &self.last_telemetry.log_path {
                    ui.label(RichText::new(path).font(regular(13.0)).color(colors(ui.ctx()).quiet));
                }
            }
            Row::Benchmark => {
                let idle = self.benchmark.is_none();
                if line(ui, i, None, |ui| ui.add_enabled_ui(idle, |ui| button(ui, None, "Run", Kind::Normal).clicked()).inner) {
                    let ctx = ui.ctx().clone();
                    self.start_benchmark(&ctx);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_searches_still_find_something() {
        for q in ["parallax", "bloom", "sapphire", "rise", "sharps", "midnight", "random", "flatten", "piano from above", "overlay", "midi device",
            "falls behind", "voices", "notes per second", "ring", "sysex", "velocity", "xz", "flp", "release", "vsync", "frame rate", "csv", "score", "VSYNC", "vulkan"] {
            assert!(!found(q).is_empty(), "{q}");
        }
        assert!(found("qwertz").is_empty());
    }

    #[test]
    fn explanations_fit_two_lines() { for i in ROWS { assert!(i.help.chars().count() <= 100, "{}", i.name); } }

    #[test]
    fn rows_follow_the_view_and_the_switches() {
        let mut c = Settings::default();
        assert!(applies(Row::Direction, &c) && !applies(Row::FarSpeed, &c) && !applies(Row::GlowIntensity, &c));
        (c.view, c.glow) = (ViewMode::Parallax, true);
        assert!(!applies(Row::Direction, &c) && applies(Row::FarSpeed, &c));
        c.collapse_stacks = false;
        assert!(applies(Row::Gap, &c) && !enabled(Row::Gap, &c));
        c.stats = StatsMode::Compact;
        assert!(!enabled(Row::SynthTiming, &c));
    }

    #[test]
    fn a_1280_pixel_window_at_150_percent_keeps_its_notes() { assert!(over_notes(1280.0 / 1.5) && !over_notes(900.0)); }

    #[test]
    fn limits_step_through_round_numbers_to_none() {
        assert_eq!([0.0, 30.0, 144.0, 60.0].map(|v| fps_step(v, true)), [30.0, 40.0, 150.0, 70.0]);
        assert_eq!([0.0, 30.0, 144.0, 60.0].map(|v| fps_step(v, false)), [0.0, 0.0, 140.0, 50.0]);
        assert_eq!([0.0, 1_048_576.0].map(|v| notes_step(v, true)), [1e5, 1.1e6]);
        assert_eq!([0.0, 1e5, 1_048_576.0].map(|v| notes_step(v, false)), [0.0, 0.0, 1e6]);
    }

    /// The settings that differ, by their names in the file.
    fn changed(a: &Settings, b: &Settings) -> Vec<String> {
        let [a, b] = [a, b].map(|c| serde_json::to_value(c).unwrap());
        a.as_object().unwrap().iter().filter(|(k, v)| b[k.as_str()] != **v).map(|(k, _)| k.clone()).collect()
    }

    /// Clicks near the right end of every row, in a window tall enough for all of them, and compares what that would save.
    #[test]
    fn every_row_changes_its_own_setting() {
        let start = Settings { glow: true, glow_bar: true, confetti: true, collapse_stacks: true, stats: StatsMode::Detailed,
            note_palette: NotePalette::Rainbow, ..Settings::default() };
        let on_every = [(Row::Keyboard, "keyboard_side"), (Row::FarSpeed, "parallax_far"), (Row::Fade, "matrix_fade"), (Row::FarWidth, "perspective_far"),
            (Row::Direction, "notes_rise"), (Row::Shading, "pfa_style"), (Row::KeyWidth, "piano_layout"), (Row::HideCovered, "collapse_overlaps"),
            (Row::ExactRows, "pfa_exact_rows"), (Row::Palette, "note_palette"), (Row::Theme, "ui_theme"), (Row::Stats, "stats"), (Row::SynthTiming, "synth_stats"),
            (Row::Glow, "glow"), (Row::GlowIntensity, "glow_intensity"), (Row::GlowFade, "glow_decay"), (Row::GlowSpread, "glow_spread"),
            (Row::GlowTail, "glow_tail"), (Row::GlowReach, "glow_reach"), (Row::GlowGlass, "glow_glass"), (Row::GlowOnKeys, "glow_on_keys"),
            (Row::Bar, "glow_bar"), (Row::BarHeight, "glow_bar_height"), (Row::BarSpeed, "glow_bar_speed"), (Row::BarBrightness, "glow_bar_rest"),
            (Row::BarSingle, "glow_bar_single"), (Row::Confetti, "confetti"), (Row::ConfettiAmount, "confetti_amount"), (Row::ConfettiSize, "confetti_size"),
            (Row::ConfettiGravity, "confetti_gravity"), (Row::ConfettiLife, "confetti_life"), (Row::ConfettiRainbow, "confetti_rainbow"),
            (Row::Skip, "skip_notes"), (Row::Stacks, "collapse_stacks"), (Row::Gap, "collapse_ms"), (Row::SynthLimit, "synth_limit"),
            (Row::Batch, "svms_batch"), (Row::Direct, "svms_direct"), (Row::LongData, "long_data"), (Row::Velocity, "velocity_levels"),
            (Row::Repeats, "verify_repeats"), (Row::FlpQuick, "flp_quick_start"), (Row::Details, "loading_details"), (Row::Vsync, "vsync"),
            (Row::Graphics, "graphics"), (Row::Fps, "fps_limit"), (Row::MostNotes, "max_instances"), (Row::Device, ""), (Row::Log, ""), (Row::Updates, "")];
        // (the views, presets and the benchmark have no control at the right)
        assert_eq!(on_every.len() + 3, ROWS.len());
        for (row, key) in on_every {
            let i = ROWS.iter().find(|i| i.row == row).unwrap();
            let mut cfg = start.clone();
            if row == Row::Stats { cfg.stats = StatsMode::Compact; }
            cfg.view = match row {
                Row::Keyboard => ViewMode::Horizontal,
                Row::FarSpeed => ViewMode::Parallax,
                Row::Fade => ViewMode::Matrix,
                Row::FarWidth => ViewMode::Blocks,
                _ => ViewMode::Vertical,
            };
            if !applies(row, &cfg) { continue; }
            let mut hand = crate::shots::Hand::new(cfg, (1280.0, 1600.0), 1.0);
            hand.press(Key::Comma, egui::Modifiers::COMMAND);
            hand.click_on(TABS.iter().find(|t| t.0 == i.tab).unwrap().1);
            let (before, updates) = (hand.app.cfg.clone(), hand.app.updater.enabled);
            let at = hand.find_below(i.name, 135.0).unwrap_or_else(|| panic!("{} isn't shown", i.name));
            hand.click(1240.0, at.y);
            if matches!(row, Row::Palette | Row::Theme) { hand.click(1180.0, at.y + 100.0); }
            if row == Row::Device { hand.click_on("Microsoft GS Wavetable Synth"); }
            assert_eq!(changed(&before, &hand.app.cfg).join(" "), key, "{row:?}");
            let c = &hand.app.cfg;
            let sent: Vec<PlayerCommand> = hand.sent.try_iter().collect();
            let right = match (row, sent.last()) {
                (Row::Skip, Some(PlayerCommand::SetSkipping(v))) => *v == c.skip_notes,
                (Row::Stacks | Row::Gap, Some(PlayerCommand::SetCollapse(v))) => *v == c.collapse_us(),
                (Row::SynthLimit, Some(PlayerCommand::SetSynthLimit(v))) => *v == c.synth_limit as u32,
                (Row::Batch, Some(PlayerCommand::SetSvmsBatch(v))) => *v == c.svms_batch,
                (Row::Direct, Some(PlayerCommand::SetSvmsDirect(v))) => *v == c.svms_direct,
                (Row::LongData, Some(PlayerCommand::SetLongData(v))) => *v == c.long_data,
                (Row::Device, Some(PlayerCommand::SetOutput(_))) => hand.app.output_idx == 1,
                (Row::Log, Some(PlayerCommand::SetStatsLog(v))) => *v && hand.app.log_stats,
                (Row::Updates, None) => hand.app.updater.enabled != updates,
                (Row::Skip | Row::Stacks | Row::Gap | Row::SynthLimit | Row::Batch | Row::Direct | Row::LongData | Row::Device | Row::Log, _) => false,
                (_, last) => last.is_none(),
            };
            assert!(right, "{row:?} told the player something else");
        }
    }

    #[test]
    fn the_settings_open_and_close_and_find() {
        let mut hand = crate::shots::Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
        assert!(hand.find("Search settings").is_none());
        hand.press(Key::Comma, egui::Modifiers::COMMAND);
        hand.click_on("Search settings");
        hand.type_text("velocity prec");
        assert!(hand.find("Loading").is_some() && hand.find("Velocity precision").is_some() && hand.find("Effects").is_none());
        hand.type_text("qwertz");
        assert!(hand.find("No settings match.").is_some());
        hand.press(Key::Comma, egui::Modifiers::COMMAND);
        assert!(hand.app.panel == Panel::Closed);
    }

    #[test]
    fn effects_say_where_they_show() {
        let mut hand = crate::shots::Hand::new(Settings { view: ViewMode::Matrix, ..Settings::default() }, (1280.0, 760.0), 1.0);
        hand.press(Key::Comma, egui::Modifiers::COMMAND);
        hand.click_on("Effects");
        assert!(hand.find("Key glow").is_none());
        hand.click_on("Switch to Vertical");
        assert!(hand.app.cfg.view == ViewMode::Vertical && hand.find("Key glow").is_some());
    }

    /// With little room Tempo moves into the "..." menu, which stays open while its buttons are used.
    #[test]
    fn the_menu_stays_open_for_its_steppers() {
        // (without the window's own buttons there is room for it down to 514)
        let width = if crate::chrome::OWN_TITLE_BAR { 560.0 } else { 478.0 };
        let mut hand = crate::shots::Hand::new(Settings::default(), (width, 360.0), 1.0);
        assert!(hand.find("Tempo").is_none());
        let more = hand.more();
        hand.click(more.x, more.y);
        let at = hand.find("Tempo").expect("Tempo in the menu");
        for _ in 0..2 { hand.click(at.x + 166.0, at.y); }
        assert!(hand.find("Tempo") == Some(at) && hand.app.tempo > 1.0, "{}", hand.app.tempo);
        hand.click(100.0, 250.0);
        assert!(hand.find("Tempo").is_none());
    }
}
