//! The window around the notes: the top bar (on Windows also the title bar), the seek bar, and what lies over the
//! notes: the empty screen, loading and problems.

use crate::icons::{self, Icon};
use crate::settings_ui;
use crate::theme::{colors, Colors, UiTheme};
use crate::ui::{loading_details, secs, short_time};
use crate::widgets::{self, bold, button, heavy, icon_button, menu_item, regular, Kind, Stepper};
use crate::{AppState, Loading, PlayerCommand};
use eframe::egui::viewport::ResizeDirection;
use eframe::egui::{self, pos2, vec2, Align, Align2, Color32, CornerRadius, Frame, Key, Layout, Painter, Pos2, Rect, Sense, Shape, Stroke, Ui,
    UiBuilder, Vec2, ViewportCommand, WidgetInfo, WidgetType};
use std::sync::atomic::Ordering::Relaxed;

pub const BAR_HEIGHT: f32 = 46.0;
pub const SEEK_HEIGHT: f32 = 34.0;
const GAP: f32 = 6.0;
/// Width of a window button.
const WINDOW_BUTTON: f32 = 44.0;

/// Something went wrong, or (`damaged`) not all of a file could be read.
pub struct Message { pub text: String, pub damaged: bool }

/// What is open beside the notes.
#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub enum Panel { #[default] Closed, Settings, Queue }

/// What was pressed in the top bar.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Press { Fullscreen, Previous, Next, Queue, Open, Play, Stop, Unload, Export, Diagnose, Update, Settings, Tempo(f64), NoteSpeed(f64), Drag, Minimize, Maximize, Close }

pub struct SongLine<'a> { pub name: String, pub path: String, pub summary: String, pub details: &'a dyn Fn() -> String }

/// What the top bar shows.
pub struct Bar<'a> {
    pub song: Option<SongLine<'a>>,
    pub playing: bool,
    pub settings_open: bool,
    pub queue_open: bool,
    /// More than one song in the queue: with Previous and Next.
    pub several: bool,
    /// In watch mode.
    pub watching: bool,
    /// The words of the update button, if there is an update.
    pub update: Option<&'a str>,
    pub tempo: f64,
    pub note_speed: f64,
    /// With window buttons, when it is the title bar: whether the window is maximised.
    pub window: Option<bool>,
}

/// Fewest parts to drop, in this order, so the rest fits: the summary, the words of the steppers, the word "Open", the
/// steppers with Previous and Next (into the menu).
pub fn parts_to_drop(available: f32, needed: f32, saves: [f32; 4]) -> usize {
    let mut left = needed;
    saves.iter().take_while(|&&s| { let over = left > available; left -= s; over }).count()
}

fn tempo(ui: &mut Ui, v: &mut f64) -> bool {
    let show = |v: f64| format!("{v:.2}×");
    let s = Stepper { name: "Tempo", range: 0.1..=20.0, next: widgets::round_step, show: &show, reset: Some(1.0), width: STEPPER };
    ui.push_id("tempo", |ui| widgets::stepper(ui, v, &s)).inner
        .on_hover_text("Tempo: playback speed. Faster means more notes per second for the synth.\nDrag, or click to type. Double-click: 1×.").changed()
}

fn note_speed(ui: &mut Ui, v: &mut f64) -> bool {
    let show = |v: f64| if v < 0.1 { format!("{v:.3} s") } else { format!("{v:.2} s") };
    let s = Stepper { name: "Note speed", range: 0.01..=12.0, next: widgets::round_step, show: &show, reset: None, width: STEPPER };
    ui.push_id("note_speed", |ui| widgets::stepper(ui, v, &s)).inner
        .on_hover_text("Note speed: seconds a note takes to reach the keyboard.\nDrag, or click to type.").changed()
}

/// Width of the steppers' numbers, and of all of one.
const STEPPER: f32 = 60.0;
const WHOLE_STEPPER: f32 = STEPPER + 54.0;

/// A bar along the top or the bottom of the window: with room of its own or, in watch mode, `over` the notes.
fn along<R>(ctx: &egui::Context, side: egui::panel::TopBottomSide, height: f32, over: bool, add: impl FnOnce(&mut Ui) -> R) -> R {
    let top = side == egui::panel::TopBottomSide::Top;
    let (id, fill) = (egui::Id::new(if top { "bar" } else { "seek" }), colors(ctx).bar);
    if !over {
        return egui::TopBottomPanel::new(side, id).exact_height(height).show_separator_line(false).frame(Frame::new().fill(fill)).show(ctx, add).inner;
    }
    let all = ctx.screen_rect();
    let rect = if top { all.with_max_y(all.top() + height) } else { all.with_min_y(all.bottom() - height) };
    // (at once: it is there for two seconds)
    egui::Area::new(id.with("over")).fixed_pos(rect.min).constrain(false).fade_in(false).show(ctx, |ui| {
        ui.allocate_rect(rect, Sense::hover());
        ui.painter().rect_filled(rect, 0, fill);
        add(&mut ui.new_child(UiBuilder::new().max_rect(rect)))
    }).inner
}

/// Draws the top bar; returns what was pressed in it, and where it is.
pub fn bar(ctx: &egui::Context, b: &Bar, over: bool) -> (Option<Press>, Rect) {
    let c = colors(ctx);
    let mut press = None;
    let rect = along(ctx, egui::panel::TopBottomSide::Top, BAR_HEIGHT, over, |ui| {
        let rect = ui.max_rect();
        let mut hit = |p: Press| press = Some(p);
        ui.style_mut().interaction.selectable_labels = false; // (a word would take the drag)
        // First, so that everything else lies over it.
        if b.window.is_some() {
            let empty = ui.interact(rect, ui.id().with("drag"), Sense::click_and_drag());
            if empty.double_clicked() { hit(Press::Maximize); }
            if empty.drag_started_by(egui::PointerButton::Primary) { hit(Press::Drag); }
        }
        let text = |s: &str, font| ui.painter().layout_no_wrap(s.to_owned(), font, c.text).size().x;
        let summary = b.song.as_ref().map_or(0.0, |s| widgets::steady_width(ui.ctx(), &s.summary, &regular(14.0)) + 10.0);
        let words = text("Tempo", regular(14.0)) + text("Note speed", regular(14.0)) + 4.0 * GAP;
        let open = text("Open", bold(15.0)) + 25.0 + 24.0;
        let steppers = 2.0 * (WHOLE_STEPPER + GAP) + if b.several { 2.0 * (widgets::HEIGHT + GAP) } else { 0.0 };
        let update = b.update.map_or(0.0, |u| text(u, bold(15.0)) + 24.0 + GAP);
        let icons = 5.0 * (widgets::HEIGHT + GAP) + b.window.map_or(10.0, |_| 3.0 * WINDOW_BUTTON);
        let name = b.song.as_ref().map_or(0.0, |s| text(&s.name, bold(15.0)).min(220.0)) + 20.0;
        let dropped = parts_to_drop(rect.width(), 10.0 + open + icons + name + summary + words + steppers + update, [summary, words, open - widgets::HEIGHT, steppers]);

        let has_song = b.song.is_some();
        let mut left = ui.new_child(UiBuilder::new().id_salt("left").max_rect(rect.with_min_x(rect.left() + 10.0)).layout(Layout::left_to_right(Align::Center)));
        {
            let ui = &mut left;
            ui.spacing_mut().item_spacing.x = GAP;
            let r = if dropped < 3 { button(ui, Some(Icon::Open), "Open", Kind::Quiet) } else { icon_button(ui, Icon::Open, "Open", Kind::Quiet, false) };
            if r.on_hover_text("Open a MIDI file (Ctrl+O)").clicked() { hit(Press::Open); }
            let beside = b.several && dropped < 4;
            if beside && icon_button(ui, Icon::Previous, "Previous", Kind::Quiet, false).on_hover_text("Previous (Ctrl+←)").clicked() { hit(Press::Previous); }
            ui.add_enabled_ui(has_song, |ui| {
                let (icon, name) = if b.playing { (Icon::Pause, "Pause") } else { (Icon::Play, "Play") };
                if icon_button(ui, icon, name, Kind::Main, false).on_hover_text(format!("{name} (Space)")).clicked() { hit(Press::Play); }
            });
            if beside && icon_button(ui, Icon::Next, "Next", Kind::Quiet, false).on_hover_text("Next (Ctrl+→)").clicked() { hit(Press::Next); }
            ui.add_enabled_ui(has_song, |ui| {
                if icon_button(ui, Icon::Stop, "Stop", Kind::Normal, false).on_hover_text("Stop: silence every note and go back to the start").clicked() { hit(Press::Stop); }
            });
        }

        let mut right = ui.new_child(UiBuilder::new().id_salt("right").max_rect(rect).layout(Layout::right_to_left(Align::Center)));
        {
            let ui = &mut right;
            ui.spacing_mut().item_spacing.x = 0.0;
            if let Some(maximized) = b.window {
                let size = if maximized { (Icon::Restore, "Restore") } else { (Icon::Maximize, "Maximize") };
                for ((icon, name), p) in [((Icon::Close, "Close"), Press::Close), (size, Press::Maximize), ((Icon::Minimize, "Minimize"), Press::Minimize)] {
                    if window_button(ui, icon, name) { hit(p); }
                }
            } else {
                ui.add_space(10.0);
            }
            ui.spacing_mut().item_spacing.x = GAP;
            if icon_button(ui, Icon::Gear, "Settings", Kind::Quiet, b.settings_open).on_hover_text("Settings (Ctrl+,)").clicked() { hit(Press::Settings); }
            if icon_button(ui, Icon::Queue, "Queue", Kind::Quiet, b.queue_open).on_hover_text("Queue (Ctrl+L)").clicked() { hit(Press::Queue); }
            let more = icon_button(ui, Icon::More, "More", Kind::Quiet, false).on_hover_text("More");
            let (mut t, mut s) = (b.tempo, b.note_speed);
            widgets::menu(ui, &more, 220.0, |ui| {
                if dropped == 4 && b.several {
                    if menu_item(ui, Some(Icon::Previous), "Previous", false).on_hover_text("Ctrl+←").clicked() { hit(Press::Previous); }
                    if menu_item(ui, Some(Icon::Next), "Next", false).on_hover_text("Ctrl+→").clicked() { hit(Press::Next); }
                }
                if dropped == 4 {
                    ui.spacing_mut().interact_size.y = widgets::HEIGHT; // (the words in the middle of their steppers)
                    for (name, first) in [("Tempo", true), ("Note speed", false)] {
                        ui.horizontal(|ui| {
                            ui.add_space(11.0);
                            ui.label(name);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| if first {
                                if tempo(ui, &mut t) { hit(Press::Tempo(t)); }
                            } else if note_speed(ui, &mut s) { hit(Press::NoteSpeed(s)); });
                        });
                    }
                }
                let (icon, name) = if b.watching { (Icon::Restore, "Leave fullscreen") } else { (Icon::Maximize, "Fullscreen") };
                if menu_item(ui, Some(icon), name, false).on_hover_text("F11. The bars hide while the mouse is still").clicked() { hit(Press::Fullscreen); }
                ui.add_enabled_ui(has_song, |ui| {
                    if menu_item(ui, Some(Icon::Film), "Export video", false).on_hover_text("Render the song to an MP4 with ffmpeg").clicked() { hit(Press::Export); }
                });
                if menu_item(ui, Some(Icon::Pulse), "Diagnose MIDI", false)
                    .on_hover_text("Pick a file to get its note count, tracks, size, memory, length, PPQN, tempo, most notes per second and polyphony, without playing it")
                    .clicked() { hit(Press::Diagnose); }
                ui.add_enabled_ui(has_song, |ui| {
                    if menu_item(ui, Some(Icon::Eject), "Unload", false).on_hover_text("Close the song and free its memory").clicked() { hit(Press::Unload); }
                });
            });
            if let Some(u) = b.update {
                if button(ui, None, u, Kind::Main).on_hover_text("Release notes and install").clicked() { hit(Press::Update); }
            }
            if dropped < 4 {
                if note_speed(ui, &mut s) { hit(Press::NoteSpeed(s)); }
                if dropped < 2 { ui.label(egui::RichText::new("Note speed").font(regular(14.0)).color(c.quiet)); ui.add_space(GAP); }
                if tempo(ui, &mut t) { hit(Press::Tempo(t)); }
                if dropped < 2 { ui.label(egui::RichText::new("Tempo").font(regular(14.0)).color(c.quiet)); }
            }
        }

        let room = Rect::from_x_y_ranges(left.min_rect().right() + 12.0..=right.min_rect().left() - 10.0, rect.y_range());
        let Some(song) = b.song.as_ref().filter(|_| room.width() > 20.0) else { return rect };
        let summary = if dropped == 0 { summary } else { 0.0 };
        let name = widgets::cut(ui, &song.name, bold(15.0), room.width() - summary);
        let at = Rect::from_min_size(pos2(room.left(), rect.center().y - name.size().y / 2.0), name.size());
        ui.painter().galley(at.min, name, c.text);
        // (hover only: a drag still moves the window)
        ui.interact(at, ui.id().with("name"), Sense::hover()).on_hover_text(&song.path);
        if dropped == 0 {
            let at = widgets::steady_at(ui.painter(), pos2(at.right() + 10.0, rect.center().y), Align2::LEFT_CENTER, &song.summary, &regular(14.0), c.quiet);
            ui.interact(at, ui.id().with("summary"), Sense::hover()).on_hover_ui(|ui| { ui.label((song.details)()); });
        }
        rect
    });
    (press, rect)
}

fn window_button(ui: &mut Ui, icon: Icon, name: &str) -> bool {
    let c = colors(ui.ctx());
    let (rect, r) = ui.allocate_exact_size(vec2(WINDOW_BUTTON, BAR_HEIGHT), Sense::CLICK);
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, name));
    let ink = match (r.hovered(), icon == Icon::Close) {
        (true, true) => { ui.painter().rect_filled(rect, 0, c.bad); c.bg }
        (true, false) => { ui.painter().rect_filled(rect, 0, c.hover); c.text }
        _ => c.quiet,
    };
    icons::paint(ui.painter(), icon, Rect::from_center_size(rect.center(), Vec2::splat(16.0)), ink);
    r.clicked()
}

/// What the seek bar wants.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Seek { No, Held(u64), To(u64) }

/// How far an arrow key goes.
pub const SEEK_STEP_US: u64 = 5_000_000;

pub fn seek(ui: &mut Ui, now_us: u64, duration_us: u64, enabled: bool) -> Seek {
    let c = colors(ui.ctx());
    let rect = ui.max_rect();
    let font = regular(14.0);
    // (the time takes as much room as the length, so the track stays put)
    let w = widgets::steady_width(ui.ctx(), &short_time(duration_us), &font);
    let line = Rect::from_min_size(rect.min, vec2(rect.width(), SEEK_HEIGHT));
    let track = line.shrink2(vec2(16.0 + w + 14.0, 0.0));
    let r = ui.interact(track, ui.id().with("seek"), if enabled { Sense::click_and_drag() } else { Sense::hover() });
    r.widget_info(|| WidgetInfo::slider(enabled, now_us as f64 / 1e6, "Song position in seconds"));
    let (x0, x1) = (track.left() + 8.0, track.right() - 8.0);
    let mut out = Seek::No;
    if enabled {
        let under = |p: Pos2| (((p.x - x0) / (x1 - x0)).clamp(0.0, 1.0) as f64 * duration_us as f64) as u64;
        if let Some(p) = r.interact_pointer_pos() {
            out = if r.is_pointer_button_down_on() { Seek::Held(under(p)) } else { Seek::To(under(p)) };
        } else if r.has_focus() {
            ui.memory_mut(|m| m.set_focus_lock_filter(r.id, egui::EventFilter { horizontal_arrows: true, ..Default::default() }));
            let steps = |k| ui.input(|i| i.num_presses(k)) as u64 * SEEK_STEP_US;
            let (on, back) = (steps(Key::ArrowRight), steps(Key::ArrowLeft));
            if on != back { out = Seek::To((now_us + on).saturating_sub(back).min(duration_us)); }
        }
    }
    let now = if let Seek::Held(t) | Seek::To(t) = out { t } else { now_us };
    let y = line.center().y;
    widgets::steady_at(ui.painter(), pos2(line.left() + 16.0 + w, y), Align2::RIGHT_CENTER, &short_time(now), &font, c.text);
    widgets::steady_at(ui.painter(), pos2(line.right() - 16.0, y), Align2::RIGHT_CENTER, &short_time(duration_us), &font, c.quiet);
    let bar = Rect::from_x_y_ranges(track.left() + 5.0..=track.right() - 5.0, y - 3.0..=y + 3.0);
    ui.painter().rect_filled(bar, 3, c.ctl);
    if enabled {
        let x = egui::lerp(x0..=x1, (now as f64 / duration_us.max(1) as f64).min(1.0) as f32);
        ui.painter().rect_filled(bar.with_max_x(x), 3, c.accent);
        ui.painter().circle_filled(pos2(x, y), if r.hovered() || r.is_pointer_button_down_on() { 8.5 } else { 7.5 }, c.text);
    }
    if r.has_focus() { ui.painter().rect_stroke(track.shrink2(vec2(0.0, 5.0)), CornerRadius::same(8), Stroke::new(2.0_f32, c.accent), egui::StrokeKind::Inside); }
    r.on_hover_text("Click or drag to seek (← → 5 s)");
    out
}

pub enum Notice<'a> { Loading(&'a Loading), Looking, Problem { text: &'a str, damaged: bool } }

/// What to show at the top of the notes; a running load comes first, then a search for songs.
pub fn notice<'a>(loading: Option<&'a Loading>, looking: bool, message: Option<&'a Message>) -> Option<Notice<'a>> {
    loading.map(Notice::Loading).or(looking.then_some(Notice::Looking)).or(message.map(|m| Notice::Problem { text: &m.text, damaged: m.damaged }))
}

/// Draws a notice at the top centre of `notes`; true: Cancel or Dismiss was pressed.
fn show_notice(ui: &mut Ui, notes: Rect, n: &Notice, details: bool) -> bool {
    let c = colors(ui.ctx());
    let room = notes.width() - 28.0;
    let (icon, tint, what) = match n {
        Notice::Loading(_) => (None, c.text, "Cancel"),
        Notice::Looking => (Some(Icon::Search), c.quiet, "Cancel"),
        Notice::Problem { damaged, .. } => (Some(Icon::Warning), if *damaged { c.warn } else { c.bad }, "Dismiss"),
    };
    let side = ui.painter().layout_no_wrap(what.to_owned(), bold(15.0), c.text).size().x + 24.0 + 12.0;
    let text = match n { Notice::Problem { text, .. } => text, _ => "Looking for songs…" };
    let inside = match n {
        Notice::Loading(_) => 520.0,
        _ => ui.painter().layout_no_wrap(text.to_owned(), regular(15.0), c.text).size().x.min(560.0) + 30.0 + side,
    }.min(room - 28.0).max(120.0);
    let at = Rect::from_min_size(pos2(notes.center().x - inside / 2.0 - 14.0, notes.top() + 14.0), vec2(inside + 28.0, notes.height() - 28.0));
    let mut done = false;
    let mut ui = ui.new_child(UiBuilder::new().id_salt("notice").max_rect(at));
    let card = Frame::new().fill(c.card).corner_radius(11).inner_margin(egui::Margin::symmetric(14, 10)).show(&mut ui, |ui| {
        ui.set_width(inside);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            if let Some(icon) = icon {
                let (r, _) = ui.allocate_exact_size(vec2(18.0, widgets::HEIGHT), Sense::hover());
                icons::paint(ui.painter(), icon, Rect::from_center_size(r.center(), Vec2::splat(19.0)), tint);
            }
            let wide = ui.available_width() - side;
            ui.allocate_ui_with_layout(vec2(wide, widgets::HEIGHT), Layout::top_down(Align::Min), |ui| {
                ui.set_width(wide);
                match n {
                    Notice::Problem { .. } | Notice::Looking => {
                        // One line stands in the middle of the button's height.
                        let text = ui.painter().layout(text.to_owned(), regular(15.0), c.text, wide);
                        ui.add_space(((widgets::HEIGHT - text.size().y) / 2.0).max(0.0));
                        ui.label(text);
                    }
                    Notice::Loading(l) => {
                        ui.spacing_mut().item_spacing.y = 5.0;
                        let name = widgets::cut(ui, &format!("Loading {}", l.name), bold(15.0), wide);
                        ui.label(name);
                        let part = (l.progress.bytes.load(Relaxed) as f32 / l.total.max(1) as f32).min(1.0);
                        widgets::progress(ui, part, &format!("{:.0}% · {}", part * 100.0, secs(l.started.elapsed().as_secs_f64())), wide);
                    }
                }
            });
            let r = button(ui, None, what, Kind::Normal);
            done = if !matches!(n, Notice::Problem { .. }) { r.on_hover_text("Esc") } else { r }.clicked();
        });
        if let Notice::Loading(l) = n {
            if details { ui.add_space(6.0); loading_details(ui, l); }
        }
    }).response;
    if let Notice::Loading(l) = n {
        if !details { card.on_hover_ui(|ui| loading_details(ui, l)); }
    }
    done
}

/// The bowl of the icon, `size` wide, with its middle at `at`.
fn bowl(p: &Painter, at: Pos2, size: f32, color: Color32) {
    let k = size / 100.0;
    let q = |x: f32, y: f32| at + vec2(x - 50.0, y - 47.0) * k;
    let curve = |a: Pos2, b: Pos2, c: Pos2, d: Pos2| egui::epaint::CubicBezierShape::from_points_stroke([a, b, c, d], false, Color32::TRANSPARENT, Stroke::NONE).flatten(Some(0.1));
    let mut body = curve(q(92.0, 52.0), q(92.0, 72.0), q(80.0, 84.0), q(66.0, 89.0));
    body.extend(curve(q(34.0, 89.0), q(20.0, 84.0), q(8.0, 72.0), q(8.0, 52.0)));
    p.add(Shape::convex_polygon(body, color, Stroke::NONE));
    p.rect_filled(Rect::from_min_max(q(34.0, 88.0), q(66.0, 94.0)), 0, color);
    let mut rice = curve(q(14.0, 48.0), q(17.0, 30.0), q(32.0, 21.0), q(50.0, 21.0));
    rice.extend(curve(q(50.0, 21.0), q(68.0, 21.0), q(83.0, 30.0), q(86.0, 48.0)));
    p.add(Shape::convex_polygon(rice, color, Stroke::NONE));
    for (x, y) in [(39.0, 15.0), (50.0, 14.0), (61.0, 15.0)] {
        p.add(Shape::line(curve(q(x, y), q(x - 4.0, y - 4.0), q(x + 3.0, y - 6.0), q(x, y - 11.0)), Stroke::new(3.4 * k, color)));
    }
}

/// The bowl and where to drop a file, in the middle of `rect`; returns where a button may go under it.
fn invitation(p: &Painter, rect: Rect, c: &Colors, faint: Color32, title: &str) -> Pos2 {
    let size = (rect.height() - 150.0).clamp(0.0, 150.0);
    let size = if size < 50.0 { 0.0 } else { size };
    let top = rect.center().y - (size + 16.0 + 76.0 + 34.0) / 2.0;
    if size > 0.0 { bowl(p, pos2(rect.center().x, top + size / 2.0), size, faint); }
    let y = top + size + 16.0;
    p.text(pos2(rect.center().x, y), Align2::CENTER_TOP, title, heavy(20.0), c.text);
    p.text(pos2(rect.center().x, y + 32.0), Align2::CENTER_TOP, ".mid, .midz, .flp, or an archive with one inside", regular(15.0), c.quiet);
    pos2(rect.center().x, y + 72.0)
}

/// While files are held over the window. `text`: what letting them go does.
pub fn drop_hint(ctx: &egui::Context, text: &str) {
    let (c, screen) = (colors(ctx), ctx.screen_rect());
    let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drop_hint")));
    p.rect_filled(screen, 0.0, c.bg.gamma_multiply(0.92));
    invitation(&p, screen, &c, c.accent, text);
}

impl AppState {
    pub(crate) fn top_bar(&mut self, ctx: &egui::Context, now_us: u64) {
        let song = self.current_song.as_ref().map(|s| s.data.clone());
        let details = || song.as_ref().map_or(String::new(), |s| crate::ui::load_info(s));
        let update = self.updater.waiting();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let b = Bar {
            song: song.as_ref().map(|s| SongLine {
                name: std::path::Path::new(&s.path).file_name().map_or_else(|| s.path.clone(), |n| n.to_string_lossy().into_owned()),
                path: s.path.clone(),
                summary: format!("{} notes · {}", crate::ui::si(s.midi.note_count as f64), crate::ui::bytes(s.midi.packed_bytes() as f64)),
                details: &details,
            }),
            playing: self.last_telemetry.is_playing,
            settings_open: self.panel == Panel::Settings,
            queue_open: self.panel == Panel::Queue,
            several: self.queue.songs().len() > 1,
            watching: self.watch.on,
            update: update.as_deref(),
            tempo: self.tempo,
            note_speed: self.cfg.note_speed as f64,
            window: OWN_TITLE_BAR.then_some(maximized || self.watch.on),
        };
        let window = |c| ctx.send_viewport_cmd(c);
        // Pulled down while maximized: where the mouse is on the screen, and where it held the bar (x: of its width).
        let pulled = egui::Id::new("pulled down");
        if let Some((mouse, held)) = ctx.data(|d| d.get_temp::<(Pos2, Vec2)>(pulled)).filter(|_| !maximized) {
            ctx.data_mut(|d| d.remove_temp::<(Pos2, Vec2)>(pulled));
            if let Some(outer) = ctx.input(|i| i.viewport().outer_rect) {
                window(ViewportCommand::OuterPosition(mouse - vec2(held.x * outer.width(), held.y)));
                if ctx.input(|i| i.pointer.primary_down()) { window(ViewportCommand::StartDrag); }
            }
        }
        match bar(ctx, &b, self.watch.on).0 {
            None => {}
            Some(Press::Fullscreen) => self.toggle_watch(ctx),
            Some(Press::Maximize) if self.watch.on => self.toggle_watch(ctx),
            Some(Press::Drag) if self.watch.on => {}
            Some(Press::Open) => self.open_file(false),
            Some(Press::Previous) => self.previous_song(now_us),
            Some(Press::Next) => self.next_song(),
            Some(Press::Queue) => self.toggle_panel(Panel::Queue),
            Some(Press::Play) => self.toggle_play(now_us),
            Some(Press::Stop) => self.stop(),
            Some(Press::Unload) => self.unload(),
            Some(Press::Export) => if let Some(s) = &song { self.export.show_for(&s.path, &self.cfg) },
            Some(Press::Diagnose) => self.start_diagnose(ctx),
            Some(Press::Update) => self.updater.open_window(),
            Some(Press::Settings) => self.toggle_panel(Panel::Settings),
            Some(Press::Tempo(t)) => {
                self.tempo = t;
                self.clock.set_speed(t);
            }
            Some(Press::NoteSpeed(s)) => self.cfg.note_speed = s as f32,
            Some(Press::Drag) => {
                let (inner, outer, by) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().outer_rect, i.pointer.press_origin().zip(i.pointer.latest_pos())));
                if let (Some(inner), Some(outer), Some((from, to))) = (inner, outer, by) {
                    if maximized {
                        // Windows restores a window that is pulled down only while its snapping is on. Off, it doesn't
                        // answer, and winit then waits for that drag's end and starts no other.
                        window(ViewportCommand::Maximized(false));
                        ctx.data_mut(|d| d.insert_temp(pulled, (inner.min + to.to_vec2(), vec2(from.x / inner.width(), from.y))));
                    } else {
                        // The mouse has moved a little by the time it counts as a drag: the window catches up first.
                        window(ViewportCommand::OuterPosition(outer.min + (to - from)));
                        window(ViewportCommand::StartDrag);
                    }
                }
            }
            Some(Press::Minimize) => window(ViewportCommand::Minimized(true)),
            Some(Press::Maximize) => window(ViewportCommand::Maximized(!maximized)),
            Some(Press::Close) => window(ViewportCommand::Close),
        }
    }

    /// Puts the time under the mouse into `now_us` while the bar is held.
    pub(crate) fn seek_bar(&mut self, ctx: &egui::Context, now_us: &mut u64, duration_us: u64) {
        let has_song = self.current_song.is_some();
        let out = along(ctx, egui::panel::TopBottomSide::Bottom, SEEK_HEIGHT, self.watch.on,
            |ui| seek(ui, *now_us, if has_song { duration_us } else { 0 }, has_song));
        self.slider_override_us = None;
        match out {
            Seek::No => {}
            Seek::Held(t) => {
                self.slider_override_us = Some(t);
                *now_us = t;
            }
            Seek::To(t) => {
                self.seek(t);
                *now_us = t;
            }
        }
    }

    /// The empty screen, loading and problems. They never change the size of the notes.
    pub(crate) fn over_notes(&mut self, ui: &mut Ui, notes: Rect) {
        if self.idle() {
            // The notes' ground is dark in every theme.
            let c = UiTheme::Dark.colors();
            let at = invitation(ui.painter(), notes, &c, c.ctl, "Drop a MIDI file here");
            let place = Rect::from_center_size(at + vec2(0.0, 17.0), vec2(130.0, widgets::HEIGHT));
            let mut ui = ui.new_child(UiBuilder::new().id_salt("empty").max_rect(place).layout(Layout::centered_and_justified(egui::Direction::TopDown)));
            if button(&mut ui, Some(Icon::Open), "Open MIDI", Kind::Main).on_hover_text("Ctrl+O").clicked() { self.open_file(false); }
        }
        let Some(n) = notice(self.loading.as_ref(), !self.looking.is_empty(), self.message.as_ref()) else { return };
        let problem = matches!(n, Notice::Problem { .. });
        let details = self.cfg.loading_details;
        // A panel that lies over the notes leaves the notice what it doesn't cover, or, where that is too little, lies under it.
        let over = self.watch.on || settings_ui::over_notes(ui.ctx().screen_rect().width());
        let covered = if self.panel != Panel::Closed && over { settings_ui::WIDTH } else { 0.0 };
        let notes = if self.watch.on && self.watch.shown { notes.with_min_y(notes.top() + BAR_HEIGHT) } else { notes };
        let free = notes.with_max_x(notes.right() - covered);
        let done = if free.width() >= 400.0 { show_notice(ui, free, &n, details) } else {
            egui::Area::new(egui::Id::new("notice")).order(egui::Order::Foreground).fixed_pos(notes.min).constrain(false)
                .show(ui.ctx(), |ui| show_notice(ui, notes, &n, details)).inner
        };
        if done {
            if problem { self.message = None } else { self.cancel_loading() }
        }
    }

    /// F11: fullscreen, with the bars over the notes while the mouse moves.
    pub(crate) fn toggle_watch(&mut self, ctx: &egui::Context) {
        let on = !self.watch.on;
        self.watch.set(on, ctx.input(|i| i.time));
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(on));
    }

    fn dialog_open(&self) -> bool {
        self.export.open || self.benchmark.is_some() || self.diagnose.is_some() || self.choosing.is_some() || self.updater.is_open()
    }

    /// Before anything is drawn: the keys of watch mode, and whether the bars show.
    pub(crate) fn watch_frame(&mut self, ctx: &egui::Context) -> bool {
        if let Some(fullscreen) = ctx.input(|i| i.viewport().fullscreen) { self.watch.window(fullscreen); }
        let esc = |i: &mut egui::InputState| i.consume_key(egui::Modifiers::NONE, Key::Escape);
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::F11)) || self.watch.on && !self.watch.busy && ctx.input_mut(esc) { self.toggle_watch(ctx); }
        let (now, mouse, stirred) = ctx.input(|i| (i.time, i.pointer.latest_pos(), i.pointer.any_pressed() || i.raw_scroll_delta != Vec2::ZERO));
        let all = ctx.screen_rect();
        let on_bar = self.watch.shown && mouse.is_some_and(|m| all.contains(m) && (m.y < all.top() + BAR_HEIGHT || m.y > all.bottom() - SEEK_HEIGHT));
        let held = on_bar || self.panel != Panel::Closed || egui::Popup::is_any_open(ctx) || self.dialog_open() || self.idle()
            || self.slider_override_us.is_some() || ctx.wants_keyboard_input();
        self.watch.bars(now, mouse, stirred, held)
    }

    /// After everything is drawn.
    pub(crate) fn watch_end(&mut self, ctx: &egui::Context) {
        self.watch.busy = self.loading.is_some() || !self.looking.is_empty() || self.dialog_open() || egui::Popup::is_any_open(ctx) || ctx.wants_keyboard_input();
        self.watch.keep_screen(self.watch.on && (self.last_telemetry.is_playing || self.loading.is_some() || self.skip_at.is_some()));
        if self.watch.on && !self.watch.shown { ctx.set_cursor_icon(egui::CursorIcon::None); }
    }

    pub(crate) fn unload(&mut self) {
        self.slider_override_us = None;
        self.playback_time_us = 0;
        self.last_telemetry.is_playing = false;
        self.current_song = None;
        self.queue.unloaded();
        (self.skip_at, self.over) = (None, false);
        self.reset_visible_indices();
        self.clock.reset();
        let _ = self.cmd_tx.send(PlayerCommand::Stop);
    }
}

/// Whether the top bar is the window's title bar. Not on Linux: what a window without one can do differs too much there.
pub const OWN_TITLE_BAR: bool = cfg!(windows);

/// How far in from its edges a window without the system's frame is resized.
const GRIP: f32 = 5.0;

pub fn edge(pos: Pos2, window: Rect, grip: f32) -> Option<ResizeDirection> {
    use ResizeDirection::*;
    let (left, right) = (pos.x < window.left() + grip, pos.x > window.right() - grip);
    let (top, bottom) = (pos.y < window.top() + grip, pos.y > window.bottom() - grip);
    Some(match (left, right, top, bottom) {
        (true, _, true, _) => NorthWest,
        (_, true, true, _) => NorthEast,
        (true, _, _, true) => SouthWest,
        (_, true, _, true) => SouthEast,
        (true, ..) => West,
        (_, true, ..) => East,
        (_, _, true, _) => North,
        (_, _, _, true) => South,
        _ => return None,
    })
}

/// Lets the edges resize the window. Last in the frame, so that their cursor wins.
pub fn resize_edges(ctx: &egui::Context) {
    use egui::CursorIcon as C;
    if !OWN_TITLE_BAR || ctx.input(|i| i.viewport().maximized.unwrap_or(false) || i.viewport().fullscreen.unwrap_or(false)) { return; }
    // Over everything else, or a press in the corner would close the window too.
    let w = ctx.screen_rect();
    for (i, side) in [w.with_max_x(w.left() + GRIP), w.with_min_x(w.right() - GRIP), w.with_max_y(w.top() + GRIP), w.with_min_y(w.bottom() - GRIP)].into_iter().enumerate() {
        egui::Area::new(egui::Id::new(("edge", i))).order(egui::Order::Tooltip).fixed_pos(side.min).constrain(false)
            .show(ctx, |ui| { ui.allocate_rect(side, Sense::DRAG); });
    }
    let (pos, pressed, held) = ctx.input(|i| (i.pointer.latest_pos(), i.pointer.primary_pressed(), i.pointer.any_down()));
    let Some(dir) = pos.and_then(|p| edge(p, w, GRIP)).filter(|_| pressed || !held) else { return };
    use ResizeDirection::*;
    ctx.set_cursor_icon(match dir {
        North => C::ResizeNorth, South => C::ResizeSouth, East => C::ResizeEast, West => C::ResizeWest,
        NorthEast => C::ResizeNorthEast, SouthEast => C::ResizeSouthEast, NorthWest => C::ResizeNorthWest, SouthWest => C::ResizeSouthWest,
    });
    if pressed { ctx.send_viewport_cmd(ViewportCommand::BeginResize(dir)); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, RawInput};

    #[test]
    fn the_bar_drops_the_least_it_can() {
        let saves = [150.0, 130.0, 45.0, 260.0];
        for (room, want) in [(1000.0, 0), (999.0, 1), (850.0, 1), (849.0, 2), (720.0, 2), (675.0, 3), (674.0, 4), (100.0, 4)] {
            assert_eq!(parts_to_drop(room, 1000.0, saves), want, "{room}");
        }
    }

    /// What a click at every tenth point of the bar does, and whether one opened the menu.
    fn sweep(width: f32, name: &str, update: Option<&str>, several: bool) -> (Vec<Press>, bool) { sweep_over(width, name, update, several, false) }

    fn sweep_over(width: f32, name: &str, update: Option<&str>, several: bool, over: bool) -> (Vec<Press>, bool) {
        let song = SongLine { name: name.into(), path: String::new(), summary: "529.4M notes · 35.9 MB".into(), details: &|| String::new() };
        let b = Bar { song: Some(song), playing: false, settings_open: false, queue_open: false, several, watching: over, update, tempo: 1.0, note_speed: 0.3, window: Some(false) };
        let (mut presses, mut menu) = (vec![], false);
        for x in (5..width as i32).step_by(10) {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::cjk::definitions(false));
            let pos = pos2(x as f32, 23.0);
            let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
            // (the first frame of what lies over something only measures it)
            for events in [vec![], vec![Event::PointerMoved(pos)], vec![button(true)], vec![button(false)], vec![]] {
                let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 360.0))), events, ..Default::default() };
                let _ = ctx.run(input, |ctx| {
                    let (press, rect) = bar(ctx, &b, over);
                    assert_eq!((rect.width(), rect.height()), (width, 46.0));
                    presses.extend(press);
                });
            }
            menu |= egui::Popup::is_any_open(&ctx);
        }
        (presses, menu)
    }

    #[test]
    fn everything_that_must_stay_can_be_pressed_in_a_560_wide_window() {
        for name in ["a".repeat(300), "東方紅魔郷".repeat(40), String::new()] {
            for (update, several) in [(None, false), (Some("Update to v0.10.0"), false), (Some("Update to v0.10.0"), true)] {
                let (presses, menu) = sweep(560.0, &name, update, several);
                for want in [Press::Open, Press::Play, Press::Stop, Press::Settings, Press::Queue, Press::Minimize, Press::Maximize, Press::Close] {
                    assert!(presses.contains(&want), "{want:?}");
                }
                assert!(menu && presses.contains(&Press::Update) == update.is_some());
            }
        }
    }

    #[test]
    fn a_wide_bar_has_the_steppers() {
        let (presses, _) = sweep(1280.0, "Song.mid", None, false);
        assert!(presses.contains(&Press::Tempo(1.1)) && presses.contains(&Press::Tempo(0.95)), "{presses:?}");
        assert!(presses.contains(&Press::NoteSpeed(0.32)) && presses.contains(&Press::NoteSpeed(0.28)));
    }

    #[test]
    fn the_bar_over_the_notes_is_the_same_bar() {
        for width in [560.0, 1280.0] {
            assert_eq!(sweep_over(width, "Song.mid", None, true, true), sweep(width, "Song.mid", None, true));
        }
    }

    #[test]
    fn a_wide_bar_has_previous_and_next_only_for_several_songs() {
        for several in [false, true] {
            let (presses, _) = sweep(1280.0, "Song.mid", None, several);
            assert_eq!((presses.contains(&Press::Previous), presses.contains(&Press::Next)), (several, several));
        }
    }

    #[test]
    fn a_running_load_hides_an_older_problem() {
        let (_tx, rx) = crossbeam_channel::bounded(1);
        let l = Loading { name: String::new(), path: String::new(), rx, progress: Default::default(), total: 1, started: std::time::Instant::now() };
        let m = Message { text: "x".into(), damaged: false };
        assert!(matches!(notice(Some(&l), true, Some(&m)), Some(Notice::Loading(_))));
        assert!(matches!(notice(None, true, Some(&m)), Some(Notice::Looking)));
        assert!(matches!(notice(None, false, Some(&m)), Some(Notice::Problem { damaged: false, .. })));
        assert!(notice(None, false, None).is_none());
    }

    #[test]
    fn the_seek_bar_follows_the_mouse_and_seeks_when_it_lets_go() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::cjk::definitions(false));
        let run = |events: Vec<Event>| {
            let mut out = Seek::No;
            let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 400.0))), events, ..Default::default() };
            let _ = ctx.run(input, |ctx| { egui::CentralPanel::default().show(ctx, |ui| out = seek(ui, 0, 100_000_000, true)); });
            out
        };
        let button = |x, pressed| Event::PointerButton { pos: pos2(x, 20.0), button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        run(vec![Event::PointerMoved(pos2(300.0, 20.0))]);
        let Seek::Held(a) = run(vec![button(300.0, true)]) else { panic!() };
        let Seek::Held(b) = run(vec![Event::PointerMoved(pos2(700.0, 20.0))]) else { panic!() };
        assert!(a > 15_000_000 && a < 35_000_000 && b > 60_000_000 && b < 80_000_000, "{a} {b}");
        assert_eq!(run(vec![button(700.0, false)]), Seek::To(b));
        assert_eq!(run(vec![]), Seek::No);
    }

    /// What pressing at `from`, and letting go at `to`, does to an 800 x 600 window without a song.
    fn grab(from: Pos2, to: Pos2) -> (Vec<Press>, Vec<ViewportCommand>) {
        let b = Bar { song: None, playing: false, settings_open: false, queue_open: false, several: false, watching: false, update: None, tempo: 1.0, note_speed: 0.3, window: Some(false) };
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::cjk::definitions(false));
        let button = |pos, pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        let (mut presses, mut commands) = (vec![], vec![]);
        for events in [vec![Event::PointerMoved(from)], vec![], vec![button(from, true)], vec![Event::PointerMoved(to)], vec![button(to, false)], vec![]] {
            let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 600.0))), events, ..Default::default() };
            let out = ctx.run(input, |ctx| { presses.extend(bar(ctx, &b, false).0); resize_edges(ctx); });
            commands.extend(out.viewport_output.into_values().flat_map(|v| v.commands));
        }
        (presses, commands)
    }

    #[test]
    fn the_edge_beside_a_button_only_resizes() {
        if !OWN_TITLE_BAR { return; } // (the system's frame resizes the window)
        for at in [pos2(997.0, 2.0), pos2(997.0, 23.0), pos2(978.0, 2.0)] {
            let (presses, commands) = grab(at, at);
            assert!(presses.is_empty() && matches!(commands[..], [ViewportCommand::BeginResize(_)]), "{at}: {presses:?} {commands:?}");
        }
        assert_eq!(grab(pos2(978.0, 23.0), pos2(978.0, 23.0)).0, [Press::Close]);
    }

    #[test]
    fn the_words_in_the_bar_move_the_window_too() {
        for x in [300.0, 440.0, 630.0] {
            assert_eq!(grab(pos2(x, 23.0), pos2(x + 30.0, 40.0)).0, [Press::Drag], "{x}");
        }
    }

    #[test]
    fn edges_and_corners_resize() {
        use egui::viewport::ResizeDirection::*;
        let w = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        for (x, y, want) in [(1.0, 300.0, Some(West)), (799.0, 300.0, Some(East)), (400.0, 1.0, Some(North)), (400.0, 599.0, Some(South)),
            (2.0, 2.0, Some(NorthWest)), (798.0, 2.0, Some(NorthEast)), (2.0, 598.0, Some(SouthWest)), (798.0, 598.0, Some(SouthEast)), (400.0, 300.0, None)] {
            assert_eq!(edge(pos2(x, y), w, 5.0), want, "{x},{y}");
        }
    }
}
