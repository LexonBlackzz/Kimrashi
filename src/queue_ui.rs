//! The list of the queue, in the panel beside the notes.

use crate::icons::{self, Icon};
use crate::queue::Song;
use crate::theme::{colors, Colors};
use crate::ui::{bytes, commas, short_time, si};
use crate::widgets::{self, button, heavy, regular, Kind, HEIGHT};
use crate::AppState;
use eframe::egui::{self, pos2, vec2, Align, Color32, Key, Layout, Modifiers, Pos2, Rect, Sense, Stroke, Ui, Vec2, WidgetInfo, WidgetType};

/// What the open list remembers.
#[derive(Default)]
pub struct View {
    /// The song being dragged to another place.
    drag: Option<u64>,
    /// The playing song the list has scrolled to.
    shown: Option<u64>,
}

enum Act { Play(u64), Remove(u64), Move(u64, usize), Add, Clear }

fn row_id(song: u64) -> egui::Id { egui::Id::new(("queue row", song)) }

/// Where a row let go at `y` goes in a list of `n` whose first begins at `top`.
fn place(y: f32, top: f32, n: usize) -> usize { (((y - top) / HEIGHT).max(0.0) as usize).min(n.saturating_sub(1)) }

/// Room at a row's right for the button that removes it.
const REMOVE: f32 = 30.0;

/// Draws a row; whether its remove button was clicked, and what else happened to it.
fn row(ui: &mut Ui, c: &Colors, song: &Song, playing: bool, dragging: Option<u64>) -> (bool, egui::Response) {
    let (_, rect) = ui.allocate_space(vec2(ui.available_width(), HEIGHT));
    let r = ui.interact(rect, row_id(song.id), Sense::click_and_drag());
    let name = song.name();
    r.widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, true, playing, &name));
    let over = dragging.is_none() && ui.rect_contains_pointer(rect);
    let ground = if playing { c.chosen } else if over || dragging == Some(song.id) { c.hover } else { Color32::TRANSPARENT };
    ui.painter().rect_filled(rect, 8, ground);
    let mark = Rect::from_center_size(pos2(rect.left() + 15.0, rect.center().y), Vec2::splat(16.0));
    if playing { icons::paint(ui.painter(), Icon::Play, mark, c.accent); } else if song.broken { icons::paint(ui.painter(), Icon::Warning, mark, c.bad); }
    let about = match song.facts {
        _ if song.broken => "can't open".into(),
        Some((notes, us)) => format!("{} · {}", si(notes as f64), short_time(us)),
        None => bytes(song.size as f64),
    };
    let about = ui.painter().layout_no_wrap(about, regular(13.0), c.quiet);
    let end = rect.right() - REMOVE - about.size().x;
    let text = widgets::cut(ui, &name, regular(15.0), end - 10.0 - rect.left() - 28.0);
    ui.painter().galley(pos2(rect.left() + 28.0, rect.center().y - text.size().y / 2.0), text, if song.broken { c.quiet } else { c.text });
    ui.painter().galley(pos2(end, rect.center().y - about.size().y / 2.0), about, c.quiet);
    if r.has_focus() { ui.painter().rect_stroke(rect.shrink(1.0), 8, Stroke::new(2.0_f32, c.accent), egui::StrokeKind::Inside); }
    let mut remove = false;
    if over {
        let at = rect.with_min_x(rect.right() - REMOVE);
        // (Delete does it with the keyboard)
        let x = ui.interact(at, row_id(song.id).with("remove"), Sense::CLICK);
        x.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, "Remove"));
        icons::paint(ui.painter(), Icon::Close, Rect::from_center_size(at.center() + vec2(1.0, 0.0), Vec2::splat(15.0)), if x.hovered() { c.text } else { c.quiet });
        remove = x.on_hover_text("Remove (Delete)").clicked();
    }
    (remove, r.on_hover_text(song.path.to_string_lossy()))
}

impl AppState {
    pub(crate) fn queue_list(&mut self, ui: &mut Ui) {
        let c = colors(ui.ctx());
        let (songs, current) = (self.queue.songs(), self.queue.current());
        let n = songs.len();
        let mut act = None;
        ui.set_width(ui.available_width() - 6.0);
        ui.spacing_mut().interact_size.y = HEIGHT; // (the words in the middle of the buttons' height)
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Queue").font(heavy(16.0)));
            let count = match (current, n) {
                (_, 0) => String::new(),
                (Some(i), _) => format!("{} of {}", commas(i as u64 + 1), commas(n as u64)),
                (None, 1) => "1 song".into(),
                _ => format!("{} songs", commas(n as u64)),
            };
            ui.label(egui::RichText::new(count).font(regular(14.0)).color(c.quiet));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_enabled_ui(n > current.is_some() as usize, |ui| {
                    if button(ui, None, "Clear", Kind::Quiet).on_hover_text("Remove every song but the playing one").clicked() { act = Some(Act::Clear); }
                });
                if button(ui, Some(Icon::Plus), "Add", Kind::Normal).on_hover_text("Add files at the end; folders can be dropped here").clicked() { act = Some(Act::Add); }
            });
        });
        ui.add_space(6.0);
        if !self.looking.is_empty() { ui.label(egui::RichText::new("Looking for songs…").font(regular(14.0)).color(c.quiet)); }
        if n == 0 && self.looking.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| ui.label(egui::RichText::new("Drop files or a folder here.").color(c.quiet)));
        }

        let view = &mut self.queue_view;
        let mut area = egui::ScrollArea::vertical().id_salt("queue rows").auto_shrink(false);
        if let Some(i) = current.filter(|&i| view.drag.is_none() && view.shown != Some(songs[i].id)) {
            view.shown = Some(songs[i].id);
            area = area.vertical_scroll_offset((i as f32 * HEIGHT - (ui.available_height() - HEIGHT) / 2.0).max(0.0));
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        area.show_rows(ui, HEIGHT, n, |ui, rows| {
            let top = ui.cursor().top() - rows.start as f32 * HEIGHT;
            let still = egui::style::ScrollAnimation::none();
            let show = |ui: &Ui, i: usize| {
                let y = top + i as f32 * HEIGHT;
                ui.scroll_to_rect_animation(Rect::from_x_y_ranges(ui.max_rect().x_range(), y..=y + HEIGHT), None, still);
            };
            for i in rows {
                let song = &songs[i];
                let (remove, r) = row(ui, &c, song, current == Some(i), view.drag);
                if r.clicked() { act = Some(Act::Play(song.id)); }
                if r.drag_started_by(egui::PointerButton::Primary) { view.drag = Some(song.id); }
                if remove { act = Some(Act::Remove(song.id)); }
                if !r.has_focus() { continue; }
                // The arrows are the list's own: egui would look for a row on screen.
                ui.memory_mut(|m| m.set_focus_lock_filter(r.id, egui::EventFilter { vertical_arrows: true, ..Default::default() }));
                let pressed = |m, key| ui.input_mut(|i| i.consume_key(m, key));
                let moved = pressed(Modifiers::ALT, Key::ArrowDown) as i32 - pressed(Modifiers::ALT, Key::ArrowUp) as i32;
                let went = pressed(Modifiers::NONE, Key::ArrowDown) as i32 - pressed(Modifiers::NONE, Key::ArrowUp) as i32;
                let delete = pressed(Modifiers::NONE, Key::Delete);
                let beside = |by: i32| (i as i32 + by).clamp(0, n as i32 - 1) as usize;
                if moved != 0 {
                    act = Some(Act::Move(song.id, beside(moved)));
                    show(ui, beside(moved));
                } else if went != 0 || delete {
                    let to = beside(if !delete { went } else if i + 1 < n { 1 } else { -1 });
                    ui.memory_mut(|m| m.request_focus(row_id(songs[to].id)));
                    show(ui, to);
                    if delete { act = Some(Act::Remove(song.id)); }
                }
            }
            // (the pointer, not the row, says where a drag ends: that may have scrolled away)
            let Some(id) = view.drag else { return };
            let (at, held, dt) = ui.input(|i| (i.pointer.latest_pos(), i.pointer.primary_down(), i.stable_dt.min(0.1)));
            let (Some(Pos2 { y, .. }), Some(from)) = (at, songs.iter().position(|s| s.id == id)) else { view.drag = None; return };
            let to = place(y, top, n);
            if !held {
                view.drag = None;
                if to != from { act = Some(Act::Move(id, to)); }
                return;
            }
            let line = top + (to + (to > from) as usize) as f32 * HEIGHT;
            if to != from { ui.painter().hline(ui.max_rect().x_range(), line, Stroke::new(2.0_f32, c.accent)); }
            let seen = ui.clip_rect();
            let by = if y < seen.top() + 24.0 { 1.0 } else if y > seen.bottom() - 24.0 { -1.0 } else { 0.0 };
            if by != 0.0 { ui.scroll_with_delta_animation(vec2(0.0, by * 600.0 * dt), still); }
        });
        match act {
            None => {}
            Some(Act::Play(id)) => self.play_song(id),
            Some(Act::Remove(id)) => { self.queue.remove(id); self.forget_removed(); }
            Some(Act::Move(id, to)) => self.queue.move_to(id, to),
            Some(Act::Add) => self.open_file(true),
            Some(Act::Clear) => { self.queue.clear(); self.forget_removed(); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::Panel;
    use crate::queue::Song;
    use crate::shots::{playing, Hand, Songs};
    use crate::Settings;

    const THREE: [&str; 3] = ["1 one.mid", "2 two.mid", "3 three.mid"];

    /// Three songs, the first playing, with the list open.
    fn open(test: &str) -> (Songs, Hand) {
        let songs = Songs::new(test, &THREE);
        let mut hand = songs.play(&THREE);
        hand.press(Key::L, Modifiers::COMMAND);
        hand.seconds(0.2);
        (songs, hand)
    }

    fn order(hand: &Hand) -> String { hand.app.queue.songs().iter().map(|s| s.name().chars().next().unwrap()).collect() }

    /// The row of a song (the top bar has the playing one's name too).
    fn row(hand: &Hand, name: &str) -> Pos2 { hand.find_below(name, 46.0).unwrap_or_else(|| panic!("no row {name}")) }

    #[test]
    fn a_row_lands_where_the_line_is() {
        let h = widgets::HEIGHT;
        for (y, n, want) in [(50.0, 5, 0), (100.0 + 2.5 * h, 5, 2), (9000.0, 5, 4), (100.0 + 2.5 * h, 1, 0), (0.0, 0, 0)] {
            assert_eq!(place(y, 100.0, n), want, "{y} {n}");
        }
    }

    #[test]
    fn the_list_plays_a_song() {
        let (_songs, mut hand) = open("list_plays");
        assert!(hand.find("Queue").is_some() && hand.find("1 of 3").is_some());
        assert!(hand.count("10 · 0:0") == 1, "what is known of the first");
        let at = row(&hand, THREE[2]);
        hand.click(at.x, at.y);
        hand.until(|app| playing(app) == THREE[2]);
        hand.seconds(0.1);
        assert!(hand.find("3 of 3").is_some());
    }

    #[test]
    fn a_dragged_song_moves() {
        let (_songs, mut hand) = open("list_drag");
        let (from, last) = (row(&hand, THREE[0]), row(&hand, THREE[2]));
        hand.drag(from, last + vec2(0.0, 5.0));
        assert_eq!((order(&hand).as_str(), hand.app.queue.current()), ("231", Some(2)));
        let (from, first) = (row(&hand, THREE[0]), row(&hand, THREE[1]));
        hand.drag(from, first - vec2(0.0, 200.0));
        assert_eq!(order(&hand), "123");
        assert!(playing(&hand.app) == THREE[0] && hand.app.loading.is_none(), "a drag is no click");
    }

    #[test]
    fn songs_are_removed_and_cleared() {
        let (_songs, mut hand) = open("list_remove");
        let y = row(&hand, THREE[1]).y;
        hand.click(1280.0 - 26.0, y);
        assert_eq!(order(&hand), "13");
        assert!(hand.app.loading.is_none());
        hand.click_on("Clear");
        assert_eq!((order(&hand).as_str(), playing(&hand.app).as_str()), ("1", THREE[0]));
    }

    /// Clicks the button that removes a song.
    fn remove(hand: &mut Hand, name: &str) { let y = row(hand, name).y; hand.click(1280.0 - 26.0, y); }

    #[test]
    fn a_song_removed_while_it_loads_does_not_play() {
        let (_songs, mut hand) = open("list_remove_loading");
        hand.app.next_song();
        hand.app.loading.as_mut().unwrap().rx = crossbeam_channel::never();
        remove(&mut hand, THREE[1]);
        assert!(hand.app.loading.is_none() && playing(&hand.app) == THREE[0]);
        // Between two songs the one after it is next.
        let (_songs, mut hand) = open("list_remove_between");
        crate::shots::end(&mut hand);
        hand.app.loading.as_mut().unwrap().rx = crossbeam_channel::never();
        remove(&mut hand, THREE[1]);
        hand.until(|app| playing(app) == THREE[2]);
        // And with none left, nothing is.
        let (_songs, mut hand) = open("list_clear_between");
        crate::shots::end(&mut hand);
        hand.app.loading.as_mut().unwrap().rx = crossbeam_channel::never();
        hand.click_on("Clear");
        assert!(hand.app.idle() && hand.app.queue.songs().is_empty());
    }

    #[test]
    fn removing_an_opening_keeps_its_rest_coming() {
        let (_songs, mut hand) = open("list_remove_opening");
        let id = hand.app.queue.songs()[0].id;
        hand.app.next_song();
        hand.app.loading.as_mut().unwrap().rx = crossbeam_channel::never();
        (hand.app.loading_id, hand.app.quick) = (Some(id), Some((60_000_000, false)));
        remove(&mut hand, THREE[0]);
        assert!(hand.app.loading.is_some() && hand.app.quick.is_some());
    }

    #[test]
    fn the_list_works_with_the_keyboard() {
        let (_songs, mut hand) = open("list_keys");
        let id = hand.app.queue.songs()[0].id;
        hand.ctx.memory_mut(|m| m.request_focus(row_id(id)));
        hand.seconds(0.1);
        hand.press(Key::ArrowDown, Modifiers::ALT);
        hand.press(Key::ArrowDown, Modifiers::ALT);
        assert_eq!(order(&hand), "231");
        hand.press(Key::ArrowUp, Modifiers::ALT);
        assert_eq!(order(&hand), "213");
        assert_eq!(hand.ctx.memory(|m| m.focused()), Some(row_id(id)));
        hand.press(Key::ArrowUp, Modifiers::NONE);
        hand.press(Key::Delete, Modifiers::NONE);
        assert_eq!(order(&hand), "13");
        hand.press(Key::ArrowDown, Modifiers::NONE);
        hand.press(Key::Enter, Modifiers::NONE);
        hand.until(|app| playing(app) == THREE[2]);
    }

    #[test]
    fn tab_reaches_the_rows() {
        let (_songs, mut hand) = open("list_tab");
        let ids: Vec<_> = hand.app.queue.songs().iter().map(|s| row_id(s.id)).collect();
        for _ in 0..40 {
            hand.press(Key::Tab, Modifiers::NONE);
            if hand.ctx.memory(|m| m.focused()).is_some_and(|f| ids.contains(&f)) { return; }
        }
        panic!("no row gets the focus");
    }

    #[test]
    fn one_panel_at_a_time() {
        let songs = Songs::new("one_panel", &THREE);
        let mut hand = songs.play(&THREE);
        let wide = hand.app.notes;
        hand.press(Key::Comma, Modifiers::COMMAND);
        hand.press(Key::L, Modifiers::COMMAND);
        assert!(hand.find("Search settings").is_none() && hand.find("Queue").is_some());
        assert!((wide.width() - hand.app.notes.width() - crate::settings_ui::WIDTH).abs() < 1.0);
        hand.press(Key::Comma, Modifiers::COMMAND);
        assert!(hand.find("Search settings").is_some() && hand.find("Queue").is_none());
        hand.press(Key::L, Modifiers::COMMAND);
        hand.press(Key::L, Modifiers::COMMAND);
        assert!(hand.app.panel == Panel::Closed && hand.app.notes == wide);
    }

    #[test]
    fn a_drop_on_the_open_queue_adds() {
        let songs = Songs::new("drop_adds", &THREE);
        let mut hand = songs.play(&[THREE[2]]);
        hand.press(Key::L, Modifiers::COMMAND);
        songs.drop_on(&mut hand, &[THREE[0]]);
        hand.seconds(1.0);
        assert_eq!((order(&hand).as_str(), playing(&hand.app).as_str(), hand.app.loading.is_none()), ("31", THREE[2], true));
        hand.press(Key::L, Modifiers::COMMAND);
        songs.drop_on(&mut hand, &[THREE[1]]);
        hand.until(|app| playing(app) == THREE[1]);
        assert_eq!(order(&hand), "2");
    }

    #[test]
    fn a_drop_on_the_open_empty_queue_plays() {
        let songs = Songs::new("drop_plays", &THREE);
        let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
        hand.press(Key::L, Modifiers::COMMAND);
        assert!(hand.find("Drop files or a folder here.").is_some());
        songs.drop_on(&mut hand, &[THREE[1], THREE[0]]);
        hand.until(|app| playing(app) == THREE[0]);
    }

    #[test]
    fn ten_thousand_songs_draw_quickly_and_the_playing_one_shows() {
        let songs = Songs::new("ten_thousand", &["9000.mid"]);
        let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
        let all = (0..10_000).map(|k| Song::new(songs.0.join(format!("{k}.mid")), None)).collect();
        hand.app.enqueue(all, false);
        hand.app.drop_load();
        let id = hand.app.queue.songs()[9000].id;
        hand.app.play_song(id);
        hand.until(|app| app.current_song.is_some());
        hand.press(Key::L, Modifiers::COMMAND);
        hand.seconds(0.2);
        assert!(hand.count(".mid") < 100, "{}", hand.count(".mid"));
        assert!(hand.find_below("9000.mid", 46.0).is_some() && hand.find("9,001 of 10,000").is_some());
    }

    /// With little room Previous and Next are in the menu.
    #[test]
    fn a_narrow_window_has_next_in_the_menu() {
        let songs = Songs::new("narrow_next", &THREE);
        let mut hand = songs.play(&THREE);
        hand.resize(if crate::chrome::OWN_TITLE_BAR { 560.0 } else { 478.0 }, 360.0);
        let more = hand.more();
        hand.click(more.x, more.y);
        assert!(hand.find("Previous").is_some());
        hand.click_on("Next");
        hand.until(|app| playing(app) == THREE[1]);
    }
}
