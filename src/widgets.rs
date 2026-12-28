//! The interface's own controls. egui does the input, focus, text and layout; what they look like is here, in the
//! colours of the theme (`theme::colors`). Tab gives a control the focus, a click doesn't (but for text fields),
//! so that Space still plays or pauses after one.

use crate::cjk::{BOLD, HEAVY};
use crate::icons::{self, Icon};
use crate::theme::{colors, Colors};
use eframe::egui::{self, pos2, vec2, Align, Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Key, Margin, Pos2, Rect, Response, Sense,
    Stroke, StrokeKind, Ui, Vec2, WidgetInfo, WidgetType};
use std::ops::RangeInclusive;

/// Height of everything that stands in a row.
pub const HEIGHT: f32 = 34.0;
const RADIUS: u8 = 8;

pub fn regular(size: f32) -> FontId { FontId::proportional(size) }
pub fn bold(size: f32) -> FontId { FontId::new(size, FontFamily::Name(BOLD.into())) }
pub fn heavy(size: f32) -> FontId { FontId::new(size, FontFamily::Name(HEAVY.into())) }

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// What a bar or dialog is mostly for, in the accent colour.
    Main,
    Normal,
    /// No ground of its own until the mouse is over it.
    Quiet,
}

/// The ring around a control that has the keyboard's focus.
fn focus_ring(ui: &Ui, r: &Response, rect: Rect, radius: u8) {
    if r.has_focus() {
        ui.painter().rect_stroke(rect.expand(1.0), CornerRadius::same(radius + 1), Stroke::new(2.0_f32, colors(ui.ctx()).accent), StrokeKind::Outside);
    }
}

/// (ground, what is on it)
fn dress(c: &Colors, kind: Kind, over: bool) -> (Color32, Color32) {
    match (kind, over) {
        (Kind::Main, false) => (c.accent, c.on_accent),
        (Kind::Main, true) => (c.accent.lerp_to_gamma(Color32::WHITE, 0.18), c.on_accent),
        (Kind::Normal, false) => (c.ctl, c.text),
        (Kind::Quiet, false) => (Color32::TRANSPARENT, c.text),
        (_, true) => (c.hover, c.text),
    }
}

fn over(r: &Response) -> bool { r.hovered() || r.is_pointer_button_down_on() }

pub fn button(ui: &mut Ui, icon: Option<Icon>, text: &str, kind: Kind) -> Response {
    let c = colors(ui.ctx());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), bold(15.0), Color32::PLACEHOLDER);
    let icon_room = if icon.is_some() { 25.0 } else { 0.0 };
    let (rect, r) = ui.allocate_exact_size(vec2(galley.size().x + icon_room + 24.0, HEIGHT), Sense::click());
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Button, r.enabled(), text));
    let (ground, ink) = dress(&c, kind, over(&r));
    ui.painter().rect_filled(rect, RADIUS, ground);
    if let Some(icon) = icon {
        icons::paint(ui.painter(), icon, Rect::from_center_size(rect.left_center() + vec2(12.0 + 8.5, 0.0), Vec2::splat(18.0)), ink);
    }
    ui.painter().galley(pos2(rect.left() + 12.0 + icon_room, rect.center().y - galley.size().y / 2.0), galley, ink);
    focus_ring(ui, &r, rect, RADIUS);
    r
}

/// A square button. `name` says what it does, on hover and to screen readers; `on`: what it opens is open.
pub fn icon_button(ui: &mut Ui, icon: Icon, name: &str, kind: Kind, on: bool) -> Response {
    let c = colors(ui.ctx());
    let (rect, r) = ui.allocate_exact_size(Vec2::splat(HEIGHT), Sense::click());
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Button, r.enabled(), name));
    let (ground, ink) = if on { (c.chosen, c.text) } else { dress(&c, kind, over(&r)) };
    ui.painter().rect_filled(rect, RADIUS, ground);
    icons::paint(ui.painter(), icon, Rect::from_center_size(rect.center(), Vec2::splat(19.0)), ink);
    focus_ring(ui, &r, rect, RADIUS);
    r
}

pub fn switch(ui: &mut Ui, on: &mut bool, name: &str) -> Response {
    let c = colors(ui.ctx());
    let (rect, mut r) = ui.allocate_exact_size(vec2(42.0, 24.0), Sense::click());
    if r.clicked() {
        *on = !*on;
        r.mark_changed();
    }
    r.widget_info(|| WidgetInfo::selected(WidgetType::Checkbox, r.enabled(), *on, name));
    let t = ui.ctx().animate_bool_with_time(r.id, *on, 0.1);
    let (ground, knob) = if *on { (c.accent, c.on_accent) } else { (if over(&r) { c.hover } else { c.ctl }, c.quiet) };
    ui.painter().rect_filled(rect, 12, ground);
    ui.painter().circle_filled(pos2(egui::lerp(rect.left() + 12.0..=rect.right() - 12.0, t), rect.center().y), 9.0, knob);
    focus_ring(ui, &r, rect, 12);
    r
}

/// One of a row of words (in `segments` and `tabs`).
fn word(ui: &mut Ui, text: &str, chosen: bool, height: f32) -> Response {
    let c = colors(ui.ctx());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), bold(14.0), Color32::PLACEHOLDER);
    let (rect, r) = ui.allocate_exact_size(vec2(galley.size().x + 20.0, height), Sense::click());
    r.widget_info(|| WidgetInfo::selected(WidgetType::RadioButton, r.enabled(), chosen, text));
    if chosen { ui.painter().rect_filled(rect, 7, c.ctl); }
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, if chosen || over(&r) { c.text } else { c.quiet });
    focus_ring(ui, &r, rect, 7);
    r
}

fn words<T: PartialEq + Copy>(ui: &mut Ui, value: &mut T, options: &[(T, &str)], height: f32) -> Response {
    let row = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let mut picked = false;
        for &(v, text) in options {
            if word(ui, text, *value == v, height).clicked() && *value != v {
                *value = v;
                picked = true;
            }
        }
        picked
    });
    let mut r = row.response;
    if row.inner { r.mark_changed(); }
    r
}

/// A choice between a few things that all fit.
pub fn segments<T: PartialEq + Copy>(ui: &mut Ui, value: &mut T, options: &[(T, &str)]) -> Response {
    let c = colors(ui.ctx());
    Frame::new().fill(c.bg).corner_radius(9).inner_margin(3).show(ui, |ui| words(ui, value, options, 27.0)).inner
}

/// How high `segments` is, and how wide it will be.
pub const SEGMENTS: f32 = 33.0;

pub fn segments_width<T>(ui: &Ui, options: &[(T, &str)]) -> f32 {
    6.0 + options.iter().map(|o| ui.painter().layout_no_wrap(o.1.to_owned(), bold(14.0), Color32::PLACEHOLDER).size().x + 20.0).sum::<f32>()
}

/// A choice shown as a picture (`shapes`, convex, on a ground of 80 by 46) over its name.
pub fn tile(ui: &mut Ui, width: f32, name: &str, chosen: bool, shapes: &[&[(f32, f32)]]) -> Response {
    let c = colors(ui.ctx());
    let (rect, r) = ui.allocate_exact_size(vec2(width, 68.0), Sense::click());
    r.widget_info(|| WidgetInfo::selected(WidgetType::RadioButton, r.enabled(), chosen, name));
    let (ground, ink) = if chosen { (c.chosen, c.text) } else if over(&r) { (c.hover, c.text) } else { (c.bg, c.quiet) };
    ui.painter().rect_filled(rect, 9, ground);
    let s = 34.0 / 46.0;
    let at = pos2(rect.center().x - 40.0 * s, rect.top() + 6.0);
    for shape in shapes {
        let points = shape.iter().map(|&(x, y)| at + vec2(x, y) * s).collect();
        ui.painter().add(egui::Shape::convex_polygon(points, if chosen { c.accent } else { ink }, Stroke::NONE));
    }
    ui.painter().text(pos2(rect.center().x, rect.bottom() - 15.0), Align2::CENTER_CENTER, name, bold(14.0), ink);
    focus_ring(ui, &r, rect, 9);
    r
}

pub fn tabs<T: PartialEq + Copy>(ui: &mut Ui, value: &mut T, options: &[(T, &str)]) -> Response { words(ui, value, options, 30.0) }

/// A line of a menu or an opened dropdown.
pub fn menu_item(ui: &mut Ui, icon: Option<Icon>, text: &str, chosen: bool) -> Response {
    let c = colors(ui.ctx());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), regular(15.0), Color32::PLACEHOLDER);
    let icon_room = if icon.is_some() { 27.0 } else { 0.0 };
    let width = (galley.size().x + icon_room + 22.0).max(ui.available_width());
    let (rect, r) = ui.allocate_exact_size(vec2(width, 32.0), Sense::click());
    r.widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, r.enabled(), chosen, text));
    let ground = if chosen { c.chosen } else if over(&r) || r.has_focus() { c.hover } else { Color32::TRANSPARENT };
    ui.painter().rect_filled(rect, 6, ground);
    if let Some(icon) = icon {
        icons::paint(ui.painter(), icon, Rect::from_center_size(rect.left_center() + vec2(11.0 + 9.0, 0.0), Vec2::splat(18.0)), c.text);
    }
    ui.painter().galley(pos2(rect.left() + 11.0 + icon_room, rect.center().y - galley.size().y / 2.0), galley, c.text);
    if r.clicked() { ui.close(); }
    r
}

/// A row of a list as wide as what holds it: a name, cut where it must be, and something about it at the right.
pub fn entry(ui: &mut Ui, name: &str, about: &str) -> Response {
    let c = colors(ui.ctx());
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), HEIGHT), Sense::click());
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Button, r.enabled(), name));
    if over(&r) { ui.painter().rect_filled(rect, RADIUS, c.hover); }
    let about = ui.painter().layout_no_wrap(about.to_owned(), regular(13.0), c.quiet);
    let galley = cut(ui, name, regular(15.0), rect.width() - about.size().x - 40.0);
    let short = galley.elided;
    ui.painter().galley(pos2(rect.left() + 10.0, rect.center().y - galley.size().y / 2.0), galley, c.text);
    ui.painter().galley(pos2(rect.right() - 14.0 - about.size().x, rect.center().y - about.size().y / 2.0), about, c.quiet);
    focus_ring(ui, &r, rect, RADIUS);
    if short { r.on_hover_text(name) } else { r }
}

/// What opens under `r` when it is clicked, and closes when an item in it or anything beside it is (not a stepper in it).
pub fn menu<R>(ui: &Ui, r: &Response, width: f32, add: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    let frame = Frame::new().fill(colors(ui.ctx()).ctl).corner_radius(9).inner_margin(5);
    egui::Popup::menu(r).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).frame(frame).gap(5.0).width(width).show(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        add(ui)
    }).map(|r| r.inner)
}

/// The option picked, if one was. `name` for screen readers.
pub fn dropdown(ui: &mut Ui, name: &str, current: usize, options: &[&str], width: f32) -> Option<usize> {
    let c = colors(ui.ctx());
    let (rect, r) = ui.allocate_exact_size(vec2(width, HEIGHT), Sense::click());
    let text = options.get(current).copied().unwrap_or("");
    r.widget_info(|| {
        let mut info = WidgetInfo::labeled(WidgetType::ComboBox, r.enabled(), name);
        info.current_text_value = Some(text.to_owned());
        info
    });
    ui.painter().rect_filled(rect, RADIUS, if over(&r) { c.hover } else { c.ctl });
    let room = Rect::from_min_max(rect.min + vec2(12.0, 0.0), rect.max - vec2(30.0, 0.0));
    let galley = cut(ui, text, regular(15.0), room.width());
    ui.painter().galley(pos2(room.left(), room.center().y - galley.size().y / 2.0), galley, c.text);
    icons::paint(ui.painter(), Icon::Down, Rect::from_center_size(rect.right_center() - vec2(17.0, 0.0), Vec2::splat(15.0)), c.quiet);
    focus_ring(ui, &r, rect, RADIUS);
    menu(ui, &r, width - 10.0, |ui| {
        let mut picked = None;
        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            for (i, o) in options.iter().enumerate() {
                if menu_item(ui, None, o, i == current).clicked() { picked = Some(i); }
            }
        });
        picked
    }).flatten()
}

/// `text` on one line at most `width` wide, its end replaced by "…" if it is longer.
pub fn cut(ui: &Ui, text: &str, font: FontId, width: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, Color32::PLACEHOLDER);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
    ui.fonts(|f| f.layout_job(job))
}

/// The room for a slider's value, to the left of its track.
pub const SLIDER_LABEL: f32 = 74.0;

/// A value on a track as wide as `ui.spacing().slider_width`, with what `show` makes of it to its left. `log`:
/// equal steps multiply it.
pub fn slider(ui: &mut Ui, value: &mut f64, range: RangeInclusive<f64>, log: bool, name: &str, show: &dyn Fn(f64) -> String) -> Response {
    let c = colors(ui.ctx());
    let (lo, hi) = (*range.start(), *range.end());
    let part = |v: f64| if log { (v / lo).ln() / (hi / lo).ln() } else { (v - lo) / (hi - lo) };
    let at = |t: f64| if t >= 1.0 { hi } else if t <= 0.0 { lo } else if log { two_digits(lo * (hi / lo).powf(t)).clamp(lo, hi) } else { lo + (hi - lo) * t };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        let (label, _) = ui.allocate_exact_size(vec2(SLIDER_LABEL - 12.0, 24.0), Sense::hover());
        let (id, old) = (ui.id().with(name), *value);
        let typed = typing(ui, id, label, value, &range, None);
        let (rect, mut r) = ui.allocate_exact_size(vec2(ui.spacing().slider_width, 24.0), Sense::click_and_drag());
        let track = Rect::from_center_size(rect.center(), vec2(rect.width() - 16.0, 6.0));
        // (not for the Tab key: Enter on the slider does it)
        let number = ui.interact(label, id.with("number"), Sense::CLICK).on_hover_cursor(egui::CursorIcon::Text);
        if !typed && (number.clicked() || r.has_focus() && ui.input(|i| i.key_pressed(Key::Enter))) { start_typing(ui, id, &show(*value)); }
        let mut to = None;
        if let Some(p) = r.interact_pointer_pos().filter(|_| r.is_pointer_button_down_on() || r.clicked()) {
            to = Some(((p.x - track.left()) / track.width()) as f64);
        } else if r.has_focus() {
            ui.memory_mut(|m| m.set_focus_lock_filter(r.id, egui::EventFilter { horizontal_arrows: true, ..Default::default() }));
            let steps = ui.input(|i| i.num_presses(Key::ArrowRight) as f64 - i.num_presses(Key::ArrowLeft) as f64);
            if steps != 0.0 {
                // A hundredth of the track, or as far as it takes to show another number.
                let mut t = part(*value) + steps * 0.01;
                while (0.0..1.0).contains(&t) && show(at(t)) == show(*value) { t += steps.signum() * 0.01; }
                to = Some(t);
            }
        }
        if let Some(v) = to { *value = at(v); }
        if *value != old { r.mark_changed(); }
        r.widget_info(|| WidgetInfo::slider(r.enabled(), *value, name));
        if typed {
            ui.painter().rect_stroke(label, 5, Stroke::new(2.0_f32, c.accent), StrokeKind::Outside);
        } else {
            steady_at(ui.painter(), label.right_center(), Align2::RIGHT_CENTER, &show(*value), &regular(14.0), if over(&number) { c.text } else { c.quiet });
        }
        let x = egui::lerp(track.left()..=track.right(), part(*value).clamp(0.0, 1.0) as f32);
        ui.painter().rect_filled(track.expand2(vec2(3.0, 0.0)), 3, c.ctl);
        ui.painter().rect_filled(Rect::from_min_max(track.min - vec2(3.0, 0.0), pos2(x, track.bottom())), 3, c.accent);
        ui.painter().circle_filled(pos2(x, track.center().y), if over(&r) { 8.5 } else { 7.5 }, c.text);
        focus_ring(ui, &r, rect, RADIUS);
        r
    }).inner
}

/// Starts typing over a number that shows as `text`.
fn start_typing(ui: &Ui, id: egui::Id, text: &str) {
    let text = read_number(text).map_or(String::new(), |v| v.to_string());
    let mut state = egui::text_edit::TextEditState::default();
    state.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(text.chars().count()))));
    state.store(ui.ctx(), id.with("field"));
    ui.data_mut(|d| d.insert_temp(id.with("typed"), text));
    ui.memory_mut(|m| m.request_focus(id.with("field")));
}

/// The field for a number while it is being typed; false: it isn't. A double-click makes it `reset`.
fn typing(ui: &mut Ui, id: egui::Id, place: Rect, value: &mut f64, range: &RangeInclusive<f64>, reset: Option<f64>) -> bool {
    let (typed_id, field_id) = (id.with("typed"), id.with("field"));
    let Some(mut typed) = ui.data(|d| d.get_temp::<String>(typed_id)) else { return false };
    let field = egui::TextEdit::singleline(&mut typed).id(field_id).frame(false).margin(Margin::ZERO).font(bold(15.0))
        .horizontal_align(Align::Center).vertical_align(Align::Center).text_color(colors(ui.ctx()).text);
    let r = ui.new_child(egui::UiBuilder::new().max_rect(place)).put(place, field);
    let cancelled = ui.input(|i| i.key_pressed(Key::Escape));
    if let Some(v) = reset.filter(|_| r.double_clicked()) {
        *value = v;
        ui.memory_mut(|m| m.surrender_focus(r.id));
        ui.data_mut(|d| d.remove::<String>(typed_id));
    } else if r.lost_focus() {
        if let Some(v) = read_number(&typed).filter(|_| !cancelled) { *value = v.clamp(*range.start(), *range.end()); }
        ui.data_mut(|d| d.remove::<String>(typed_id));
    } else if !r.has_focus() {
        // (what held it was closed meanwhile)
        ui.data_mut(|d| d.remove::<String>(typed_id));
    } else {
        ui.data_mut(|d| d.insert_temp(typed_id, typed));
    }
    true
}

/// A number between a minus and a plus.
pub struct Stepper<'a> {
    pub name: &'a str,
    pub range: RangeInclusive<f64>,
    /// The value after (true) or before (false) one.
    pub next: fn(f64, bool) -> f64,
    pub show: &'a dyn Fn(f64) -> String,
    /// What a double-click brings back.
    pub reset: Option<f64>,
    /// Of the number.
    pub width: f32,
}

/// How far the mouse goes sideways for one step.
const DRAG_STEP: f32 = 8.0;

/// Press minus or plus, drag the number sideways, click it and type, or give it the focus and use the arrows.
pub fn stepper(ui: &mut Ui, value: &mut f64, s: &Stepper) -> Response {
    let c = colors(ui.ctx());
    let side = 27.0;
    let (rect, mut whole) = ui.allocate_exact_size(vec2(s.width + 2.0 * side, HEIGHT), Sense::hover());
    let id = whole.id;
    let old = *value;
    let go = |v: f64, up: bool| (s.next)(v, up).clamp(*s.range.start(), *s.range.end());
    ui.painter().rect_filled(rect, RADIUS, c.ctl);
    for (up, icon) in [(false, Icon::Minus), (true, Icon::Plus)] {
        let x = if up { rect.right() - side } else { rect.left() };
        let place = Rect::from_min_size(pos2(x, rect.top()), vec2(side, HEIGHT));
        // (not for the keyboard: the number has the arrows)
        let r = ui.interact(place, id.with(up), Sense::CLICK);
        if r.clicked() { *value = go(*value, up); }
        if over(&r) { ui.painter().rect_filled(place, RADIUS, c.hover); }
        icons::paint(ui.painter(), icon, Rect::from_center_size(place.center(), Vec2::splat(14.0)), if over(&r) { c.text } else { c.quiet });
    }
    let place = Rect::from_center_size(rect.center(), vec2(s.width, HEIGHT));
    if typing(ui, id, place, value, &s.range, s.reset) {
        ui.painter().rect_stroke(rect, RADIUS, Stroke::new(2.0_f32, c.accent), StrokeKind::Outside);
    } else {
        let r = ui.interact(place, id.with("number"), Sense::click_and_drag()).on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
        r.widget_info(|| WidgetInfo { label: Some(s.name.to_owned()), ..WidgetInfo::drag_value(r.enabled(), *value) });
        if r.dragged() {
            let far = ui.data(|d| d.get_temp::<f32>(id)).unwrap_or(0.0) + r.drag_delta().x;
            for _ in 0..(far.abs() / DRAG_STEP) as usize { *value = go(*value, far > 0.0); }
            ui.data_mut(|d| d.insert_temp(id, far % DRAG_STEP));
        } else if r.clicked() {
            start_typing(ui, id, &(s.show)(*value));
        } else if r.has_focus() {
            ui.memory_mut(|m| m.set_focus_lock_filter(r.id, egui::EventFilter { horizontal_arrows: true, vertical_arrows: true, ..Default::default() }));
            let [up, down] = [[Key::ArrowRight, Key::ArrowUp], [Key::ArrowLeft, Key::ArrowDown]].map(|k| ui.input(|i| k.iter().map(|&k| i.num_presses(k)).sum::<usize>()));
            for _ in 0..up { *value = go(*value, true); }
            for _ in 0..down { *value = go(*value, false); }
        }
        if r.drag_stopped() { ui.data_mut(|d| d.remove::<f32>(id)); }
        steady_at(ui.painter(), place.center(), Align2::CENTER_CENTER, &(s.show)(*value), &bold(15.0), c.text);
        focus_ring(ui, &r, rect, RADIUS);
        whole |= r;
    }
    if *value != old { whole.mark_changed(); }
    whole
}

/// The number `s` starts with ("0,5 ×" is 0.5, "960k/s" is 960,000 and "2M" two million).
fn read_number(s: &str) -> Option<f64> {
    let s = s.trim().replace(',', ".");
    let end = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    let mut unit = s[end..].trim_start().chars();
    let times = match (unit.next(), unit.next().is_some_and(char::is_alphabetic)) {
        (Some('k' | 'K'), false) => 1e3,
        (Some('m' | 'M'), false) => 1e6,
        _ => 1.0, // (such as "keys" and "ms")
    };
    s[..end].parse::<f64>().ok().map(|v| v * times)
}

/// `v` with two digits that count.
fn two_digits(v: f64) -> f64 { let ten = 10f64.powf(v.log10().floor() - 1.0); (v / ten).round() * ten }

/// The next round value above or below `v`: in steps of 0.1 up to 2, 0.2 up to 5 and 0.5 up to 10, and so in every
/// power of ten. That is 4 to 10% each.
pub fn round_step(v: f64, up: bool) -> f64 {
    if v <= 0.0 { return v; }
    let mut ten = 10f64.powf(v.log10().floor());
    // (a bit beside `v`: what is 0.3 but for rounding counts as 0.3)
    let mut m = v / ten * if up { 1.0 + 1e-6 } else { 1.0 - 1e-6 };
    if m < 1.0 { (m, ten) = (m * 10.0, ten / 10.0); }
    let step = if m < 2.0 { 0.1 } else if m < 5.0 { 0.2 } else { 0.5 };
    let n = if up { (m / step).floor() + 1.0 } else { (m / step).ceil() - 1.0 };
    (n * step * ten * 1e9).round() / 1e9
}

pub fn text_field(ui: &mut Ui, text: &mut String, hint: &str, icon: Option<Icon>, width: f32) -> Response {
    let c = colors(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(vec2(width, HEIGHT), Sense::hover());
    ui.painter().rect_filled(rect, RADIUS, c.ctl);
    let mut room = rect.shrink2(vec2(12.0, 0.0));
    if let Some(icon) = icon {
        icons::paint(ui.painter(), icon, Rect::from_center_size(room.left_center() + vec2(8.0, 0.0), Vec2::splat(17.0)), c.quiet);
        room.min.x += 25.0;
    }
    let field = egui::TextEdit::singleline(text).frame(false).margin(Margin::ZERO).font(regular(15.0)).text_color(c.text)
        .hint_text(egui::RichText::new(hint).color(c.quiet)).vertical_align(Align::Center).desired_width(room.width());
    // (in a Ui of its own: `put` would move what comes next into the margin)
    let r = ui.new_child(egui::UiBuilder::new().max_rect(room)).put(room, field);
    if r.has_focus() { ui.painter().rect_stroke(rect, RADIUS, Stroke::new(2.0_f32, c.accent), StrokeKind::Outside); }
    r
}

pub fn progress(ui: &mut Ui, fraction: f32, text: &str, width: f32) -> Response {
    let c = colors(ui.ctx());
    let (rect, r) = ui.allocate_exact_size(vec2(width, 20.0), Sense::hover());
    r.widget_info(|| WidgetInfo::labeled(WidgetType::ProgressIndicator, true, text));
    ui.painter().rect_filled(rect, 5, c.ctl);
    let done = Rect::from_min_size(rect.min, vec2(rect.width() * fraction.clamp(0.0, 1.0), rect.height()));
    if done.width() >= 1.0 { ui.painter().rect_filled(done, 5, c.filled()); }
    steady_at(ui.painter(), rect.center(), Align2::CENTER_CENTER, text, &bold(13.0), c.text);
    r
}

pub fn card_frame(c: &Colors) -> Frame { Frame::new().fill(c.card).corner_radius(11).inner_margin(Margin::symmetric(16, 14)) }

pub fn card<R>(ui: &mut Ui, title: Option<&str>, add: impl FnOnce(&mut Ui) -> R) -> R {
    card_frame(&colors(ui.ctx())).show(ui, |ui| {
        ui.set_width(ui.available_width());
        if let Some(title) = title {
            ui.label(egui::RichText::new(title).font(heavy(16.0)));
            ui.add_space(4.0);
        }
        add(ui)
    }).inner
}

/// A window over everything, in the middle until it is moved. False: it was closed (by its button or Esc).
pub fn dialog<R>(ctx: &egui::Context, title: &str, width: f32, add: impl FnOnce(&mut Ui) -> R) -> (bool, Option<R>) {
    let c = colors(ctx);
    let screen = ctx.screen_rect();
    let width = width.min(screen.width() - 40.0);
    // (Esc first leaves a text field, which egui has done by now, or closes an opened dropdown)
    let (focus, had) = (ctx.wants_keyboard_input(), egui::Id::new("dialog had focus"));
    let focused = ctx.data_mut(|d| { let was = d.get_temp(had) == Some(true); d.insert_temp(had, focus); was });
    let mut open = focus || focused || egui::Popup::is_any_open(ctx) || !ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
    let area = egui::Area::new(egui::Id::new(("dialog", title))).pivot(Align2::CENTER_CENTER).default_pos(screen.center()).constrain_to(screen);
    let inner = area.show(ctx, |ui| {
        Frame::new().fill(c.card).corner_radius(11).inner_margin(Margin::symmetric(20, 16)).stroke(Stroke::new(1.0_f32, c.line)).show(ui, |ui| {
            ui.set_width(width - 40.0);
            ui.set_max_height(screen.height()); // (an Area offers only the room its contents took before)
            ui.horizontal(|ui| {
                let galley = cut(ui, title, heavy(19.0), width - 40.0 - HEIGHT - 10.0);
                let (rect, _) = ui.allocate_exact_size(vec2(galley.size().x, HEIGHT), Sense::hover());
                ui.painter().galley(rect.left_center() - vec2(0.0, galley.size().y / 2.0), galley, c.text);
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if icon_button(ui, Icon::Close, "Close", Kind::Quiet, false).on_hover_text("Close (Esc)").clicked() { open = false; }
                });
            });
            ui.add_space(6.0);
            egui::ScrollArea::vertical().max_height(screen.height() - 130.0).show(ui, add).inner
        }).inner
    });
    (open, Some(inner.inner))
}

/// The width of a digit's cell: that of the widest digit.
fn digit_width(ctx: &egui::Context, font: &FontId) -> f32 { ctx.fonts(|f| ('0'..='9').map(|d| f.glyph_width(font, d)).fold(0.0, f32::max)) }

/// `text` in runs of a digit each, or of what lies between digits, with their widths.
fn runs(ctx: &egui::Context, text: &str, font: &FontId) -> Vec<(String, f32)> {
    let cell = digit_width(ctx, font);
    let mut out: Vec<(String, f32)> = Vec::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            out.push((ch.to_string(), cell));
        } else {
            match out.last_mut() {
                Some((s, _)) if !s.starts_with(|c: char| c.is_ascii_digit()) => s.push(ch),
                _ => out.push((ch.to_string(), 0.0)),
            }
        }
    }
    for (s, w) in &mut out {
        if *w == 0.0 { *w = ctx.fonts(|f| f.layout_no_wrap(s.clone(), font.clone(), Color32::PLACEHOLDER)).size().x; }
    }
    out
}

pub fn steady_width(ctx: &egui::Context, text: &str, font: &FontId) -> f32 { runs(ctx, text, font).iter().map(|r| r.1).sum() }

/// Draws `text` with every digit as wide as the widest one, so that a running number doesn't push around what is
/// beside it (Figtree's digits differ in width).
pub fn steady_at(p: &egui::Painter, at: Pos2, align: Align2, text: &str, font: &FontId, color: Color32) -> Rect {
    let runs = runs(p.ctx(), text, font);
    let size = vec2(runs.iter().map(|r| r.1).sum(), p.ctx().fonts(|f| f.row_height(font)));
    let rect = align.anchor_size(at, size);
    let mut x = rect.left();
    for (s, w) in runs {
        // (a digit in the middle of its cell)
        let (x_at, a) = if s.starts_with(|c: char| c.is_ascii_digit()) { (x + w / 2.0, Align2::CENTER_CENTER) } else { (x, Align2::LEFT_CENTER) };
        p.text(pos2(x_at, rect.center().y), a, s, font.clone(), color);
        x += w;
    }
    rect
}

pub fn steady(ui: &mut Ui, text: &str, font: FontId, color: Color32) -> Response {
    let size = vec2(steady_width(ui.ctx(), text, &font), ui.fonts(|f| f.row_height(&font)));
    let (rect, r) = ui.allocate_exact_size(size, Sense::hover());
    steady_at(ui.painter(), rect.left_center(), Align2::LEFT_CENTER, text, &font, color);
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Label, true, text));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers, PointerButton, RawInput};

    enum Kind { Switch, Stepper(RangeInclusive<f64>, Option<f64>), Field, Slider, Whole }
    enum Leave { Enter, Escape, ClickElsewhere }

    /// A hand on one control in a window of its own.
    struct Hand { ctx: egui::Context, kind: Kind, on: bool, value: f64, text: String, rect: Rect, time: f64 }

    impl Hand {
        fn new(kind: Kind, value: f64) -> Self {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::cjk::definitions(false));
            let mut h = Self { ctx, kind, on: false, value, text: String::new(), rect: Rect::NOTHING, time: 0.0 };
            h.run(vec![]);
            h
        }
        fn run(&mut self, events: Vec<Event>) {
            self.time += 0.02;
            let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))), time: Some(self.time), events, ..Default::default() };
            let (kind, on, value, text, rect) = (&self.kind, &mut self.on, &mut self.value, &mut self.text, &mut self.rect);
            let _ = self.ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let r = match kind {
                        Kind::Switch => switch(ui, on, "Test"),
                        Kind::Stepper(range, reset) => stepper(ui, value, &Stepper { name: "Test", range: range.clone(), next: round_step, show: &|v| format!("{v:.2}×"), reset: *reset, width: 60.0 }),
                        Kind::Field => text_field(ui, text, "Search", None, 200.0),
                        Kind::Whole => {
                            let r = slider(ui, value, 10.0..=40.0, false, "Test", &|v| format!("{v:.0}"));
                            *value = value.round();
                            r
                        }
                        Kind::Slider => slider(ui, value, 1.0..=100.0, true, "Test", &|v| format!("{v:.0}")),
                    };
                    *rect = r.rect;
                });
            });
        }
        fn click_at(&mut self, pos: Pos2) {
            self.run(vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.run(vec![Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }]);
            }
            self.run(vec![]);
        }
        fn click(&mut self) { self.click_at(self.rect.center()); }
        fn drag(&mut self, from: Pos2, to: Pos2) {
            let button = |pos, pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
            self.run(vec![Event::PointerMoved(from)]);
            self.run(vec![button(from, true)]);
            for i in 1..=10 { self.run(vec![Event::PointerMoved(from + (to - from) * (i as f32 / 10.0))]); }
            self.run(vec![button(to, false)]);
            self.run(vec![]);
        }
        fn key(&mut self, key: Key) {
            for pressed in [true, false] {
                self.run(vec![Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE }]);
            }
            self.run(vec![]);
        }
        /// Clicks the number, replaces it and presses Enter.
        fn type_number(&mut self, s: &str) {
            self.time += 1.0; // (not a double-click with the one before)
            self.click();
            self.run(vec![Event::Text(s.into())]);
            self.key(Key::Enter);
        }
        fn typing(&self) -> bool { self.ctx.wants_keyboard_input() }
    }

    #[test]
    fn steps_go_to_the_next_round_value() {
        // Steps of 0.1 up to 2, 0.2 up to 5, 0.5 up to 10, in every power of ten.
        for (v, up, want) in [(1.0, true, 1.1), (1.0, false, 0.95), (0.3, true, 0.32), (0.3, false, 0.28), (2.0, true, 2.2), (2.0, false, 1.9),
            (4.9, true, 5.0), (0.33, true, 0.34), (0.33, false, 0.32), (0.01, true, 0.011), (10.0, false, 9.5), (0.3_f32 as f64, true, 0.32), (0.3_f32 as f64, false, 0.28)] {
            assert!((round_step(v, up) - want).abs() < 1e-9, "{v} {up}: {}", round_step(v, up));
        }
    }

    #[test]
    fn a_stepper_stays_in_its_range() {
        let mut h = Hand::new(Kind::Stepper(0.1..=20.0, Some(1.0)), 19.9);
        for _ in 0..2 {
            h.click_at(h.rect.right_center() - vec2(12.0, 0.0));
            assert_eq!(h.value, 20.0);
        }
        h.type_number("999");
        assert_eq!(h.value, 20.0);
        h.type_number("abc");
        assert_eq!(h.value, 20.0, "no number: as it was");
        h.type_number("0,5×");
        assert_eq!(h.value, 0.5);
        h.click_at(h.rect.left_center() + vec2(12.0, 0.0));
        assert_eq!(h.value, 0.48);
    }

    #[test]
    fn a_double_click_resets_a_stepper() {
        let mut h = Hand::new(Kind::Stepper(0.1..=20.0, Some(1.0)), 7.0);
        h.click();
        h.click();
        assert_eq!(h.value, 1.0);
        assert!(!h.typing());
    }

    #[test]
    fn dragging_a_steppers_number_changes_it_step_by_step() {
        let mut h = Hand::new(Kind::Stepper(0.1..=20.0, None), 1.0);
        let at = h.rect.center();
        h.drag(at, at + vec2(120.0, 0.0));
        assert!(h.value > 1.5 && round_step(round_step(h.value, true), false) == h.value, "{}", h.value);
        let high = h.value;
        h.drag(at, at - vec2(60.0, 0.0));
        assert!(h.value < high);
        assert!(!h.typing(), "a drag is no click");
    }

    #[test]
    fn a_switch_works_with_mouse_and_keyboard_but_a_click_takes_no_focus() {
        let mut h = Hand::new(Kind::Switch, 0.0);
        h.click();
        assert!(h.on && !h.typing());
        h.key(Key::Tab);
        h.key(Key::Space);
        assert!(!h.on && h.typing());
        h.key(Key::Enter);
        assert!(h.on);
    }

    #[test]
    fn arrows_move_a_slider_that_has_the_focus() {
        let mut h = Hand::new(Kind::Slider, 10.0);
        h.key(Key::ArrowRight);
        assert_eq!(h.value, 10.0, "no focus yet");
        h.key(Key::Tab);
        h.key(Key::ArrowRight);
        assert!(h.value > 10.0 && h.typing(), "{}", h.value);
        for _ in 0..200 { h.key(Key::ArrowRight); }
        assert_eq!(h.value, 100.0);
    }

    #[test]
    fn a_text_field_gives_the_focus_back() {
        for leave in [Leave::Enter, Leave::Escape, Leave::ClickElsewhere] {
            let mut h = Hand::new(Kind::Field, 0.0);
            h.click();
            assert!(h.typing());
            h.run(vec![Event::Text("a b".into())]);
            assert_eq!(h.text, "a b");
            match leave {
                Leave::Enter => h.key(Key::Enter),
                Leave::Escape => h.key(Key::Escape),
                Leave::ClickElsewhere => h.click_at(pos2(700.0, 500.0)),
            }
            assert!(!h.typing());
        }
    }

    #[test]
    fn numbers_keep_their_width() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::cjk::definitions(false));
        let _ = ctx.run(Default::default(), |ctx| {
            let w = |s: &str| steady_width(ctx, s, &bold(15.0));
            assert_eq!(w("1:11"), w("8:08"));
            assert!(w("11") < w("11.1"));
        });
    }

    #[test]
    fn escape_closes_an_open_dropdown_before_the_dialog_it_is_in() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::cjk::definitions(false));
        let (mut at, mut time) = (Rect::NOTHING, 0.0);
        let mut run = |events: Vec<Event>| {
            time += 0.02;
            let mut open = true;
            let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))), time: Some(time), events, ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                open = dialog(ctx, "Test", 400.0, |ui| {
                    at = Rect::from_min_size(ui.cursor().min, vec2(200.0, HEIGHT));
                    dropdown(ui, "Test", 0, &["One", "Two"], 200.0);
                }).0;
            });
            (open, at.center(), egui::Popup::is_any_open(&ctx))
        };
        let esc = || vec![Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }];
        run(vec![]);
        let (_, pos, _) = run(vec![]);
        run(vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] { run(vec![Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }]); }
        assert!(run(vec![]).2, "the dropdown is open");
        assert!(run(esc()).0, "Esc left the dialog open");
        assert!(!run(vec![]).2, "and closed the dropdown");
        assert!(!run(esc()).0, "the next one closes the dialog");
    }

    #[test]
    fn a_sliders_number_can_be_typed() {
        let mut h = Hand::new(Kind::Slider, 5.0);
        let number = h.rect.left_center() - vec2(20.0, 0.0);
        h.click_at(number);
        assert!(h.typing());
        h.run(vec![Event::Text("37,5".into())]);
        h.key(Key::Enter);
        assert_eq!((h.value, h.typing()), (37.5, false));
        h.time += 1.0;
        h.click_at(number);
        h.run(vec![Event::Text("900".into())]);
        h.key(Key::Enter);
        assert_eq!(h.value, 100.0);
    }

    #[test]
    fn numbers_are_read_with_their_units() {
        for (text, number) in [("1.1M/s", 1.1e6), ("960k/s", 960e3), ("2m", 2e6), ("5 k", 5e3), ("0.5 keys", 0.5), ("1 ms", 1.0), ("0,5 ×", 0.5), ("30 s", 30.0)] {
            assert_eq!(read_number(text), Some(number), "{text}");
        }
        assert_eq!(read_number("Off"), None);
    }

    /// A step is never less than what the number shows, or rounding would take it back.
    #[test]
    fn every_arrow_key_moves_a_slider() {
        let mut h = Hand::new(Kind::Whole, 20.0);
        h.key(Key::Tab);
        for expected in [21.0, 22.0] { h.key(Key::ArrowRight); assert_eq!(h.value, expected); }
        for expected in [21.0, 20.0] { h.key(Key::ArrowLeft); assert_eq!(h.value, expected); }
        h.value = 40.0;
        h.key(Key::ArrowRight);
        assert_eq!(h.value, 40.0);
    }
}
