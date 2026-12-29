//! The numbers over the notes: a card with everything or a line with little.

use crate::player::PlayerTelemetry;
use crate::settings::StatsMode;
use crate::theme::colors;
use crate::ui::{commas, format_timestamp, short_time, si};
use crate::widgets::{self, bold, heavy, regular};
use crate::svms;
use eframe::egui::{self, vec2, Align2, Frame, Margin, Rect, Sense, Ui};

pub struct Now<'a> {
    pub t: &'a PlayerTelemetry,
    pub now_us: u64,
    pub duration_us: u64,
    pub fps: f32,
    /// The synth's name.
    pub output: &'a str,
}

/// How far in from the note area's corner.
const INSET: f32 = 14.0;
const PAD: Margin = Margin::symmetric(16, 12);
/// How wide Detailed is without the synth's timing.
const WIDTH: f32 = 214.0;
/// How solid the card is: the notes show through, the numbers stay readable.
const SOLID: f32 = 0.75;

/// Notes and Compact.
pub fn line(n: &Now, mode: StatsMode) -> String {
    if mode == StatsMode::Count { return format!("{} notes", commas(n.t.notes_played)); }
    format!("{} notes · {}/s · {} sounding · {:.0} fps", si(n.t.notes_played as f64), si(n.t.nps as f64), commas(n.t.polyphony as u64), n.fps)
}

/// Detailed.
pub fn rows(n: &Now) -> Vec<(&'static str, String)> {
    let t = n.t;
    vec![
        ("Time", format!("{} / {}", short_time(n.now_us.min(n.duration_us)), short_time(n.duration_us))),
        ("Notes/s", commas(t.nps)),
        ("Sounding", commas(t.polyphony as u64)),
        ("Most at once", commas(t.peak_polyphony as u64)),
        ("Played", commas(t.notes_played)),
        ("Skipped", format!("{}/s", commas(t.skipped_nps))),
        ("Lag", format!("{:.1} ms", t.lag_us as f64 / 1000.0)),
        ("FPS", format!("{:.0}", n.fps)),
    ]
}

/// What the bar measures and how much of it there is (1 = all; SVMS can be over). Only SVMS tells its load; of
/// other synths it is known how long handing them notes takes, without the waiting for a full one.
pub fn bar(t: &PlayerTelemetry) -> (&'static str, f32) {
    match &t.svms {
        Some(s) => ("Synth load", s.load_avg / 100.0),
        None => ("Sending", (t.stats.synth_busy - t.stats.synth_wait).max(0.0)),
    }
}

pub fn is_late(lag_us: u64) -> bool { lag_us > 100_000 }

/// Synth, player and SVMS timing: headings with lines under them.
fn timing(t: &PlayerTelemetry) -> Vec<(&'static str, Vec<String>)> {
    let s = &t.stats;
    let mut out = vec![
        ("Synth", vec![
            format!("{} msg/s · {:.0} ns each ({})", si(s.msgs_per_sec as f64), s.synth_price_ns, if s.batched { "batch call" } else { "per message" }),
            format!("busy {:.0}% · waiting for it {:.0}% · worst batch {} µs", (s.synth_busy - s.synth_wait) * 100.0, s.synth_wait * 100.0, s.worst_batch_us),
        ]),
        ("Player", vec![format!("busy {:.0}% · {} ticks/s", s.sched_busy * 100.0, si(s.ticks_per_sec as f64))]),
    ];
    if let Some(s) = &t.svms {
        let mut l = vec![
            format!("load {:.0}% average · {:.0}% most, at {}", s.load_avg, s.load_max, format_timestamp(s.worst_at_us)),
            format!("{} over budget · p99 {:.0}% · {} frames at {} Hz", s.over_budget, s.p99, s.buffer_frames, s.sample_rate),
            format!("sched {:.1}% · render {:.1}% · post {:.1}% · path {}", s.schedule_pct, s.render_pct, s.post_pct, svms::paths(s.paths)),
            format!("events {}/s · late {}/s (most {:.1} ms) · skipped {:.0} ms", si(s.events_per_s), si(s.late_per_s), s.max_late_ms, s.skipped_ms),
            format!("voices {} of {} · most {} · releasing {}", si(s.active_voices as f64), si(s.max_voices as f64), si(s.peak_voices as f64), si(s.releasing_voices as f64)),
            format!("note-ons {}/s · steals {}/s · submit blocked {:.1} ms/s", si(s.note_ons_per_s), si(s.steals_per_s), s.blocked_ms_per_s),
            format!("backlog {} sched · {} ingress · {} compiled", si(s.scheduled_backlog as f64), si(s.ingress_backlog as f64), si(s.compiled_backlog as f64)),
        ];
        if s.lost > 0 { l.push(format!("{} records lost", s.lost)); }
        out.push(("SVMS", l));
    }
    out
}

/// Draws them into the corner of `notes`; a click switches between Detailed and Compact. Returns the card.
pub fn show(ui: &mut Ui, notes: Rect, n: &Now, mode: &mut StatsMode, synth: bool) -> Rect {
    let c = colors(ui.ctx());
    let dot = if is_late(n.t.lag_us) { c.bad } else { c.good };
    let room = notes.shrink(INSET);
    let id = ui.id().with("stats");
    let rect = if *mode != StatsMode::Detailed {
        let text = line(n, *mode);
        let font = bold(14.0);
        let rect = Rect::from_min_size(room.min, vec2((widgets::steady_width(ui.ctx(), &text, &font) + 41.0).min(room.width()), widgets::HEIGHT));
        let p = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        p.rect_filled(rect, 9, c.card.gamma_multiply(SOLID));
        p.circle_filled(rect.left_center() + vec2(16.5, 0.0), 4.5, dot);
        widgets::steady_at(&p, rect.left_center() + vec2(28.0, 0.0), Align2::LEFT_CENTER, &text, &font, c.text);
        rect
    } else {
        // Its place is given, so that it can't change the size of anything else.
        let mut ui = ui.new_child(egui::UiBuilder::new().id_salt("stats_card").max_rect(room));
        // Steady while the numbers change.
        let width = if synth { 372.0_f32 } else { WIDTH }.min(room.width()) - PAD.sum().x;
        Frame::new().fill(c.card.gamma_multiply(SOLID)).corner_radius(11).inner_margin(PAD).show(&mut ui, |ui| {
            egui::ScrollArea::vertical().id_salt("stats_scroll").max_height((room.height() - PAD.sum().y).max(0.0)).min_scrolled_height(0.0)
                .scroll_source(egui::scroll_area::ScrollSource::MOUSE_WHEEL).show(ui, |ui| {
                    ui.set_width(width);
                    ui.spacing_mut().item_spacing = vec2(9.0, 5.0);
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(9.0, 20.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.5, dot);
                        // ("KDMAPI (OmniMIDI.dll)": the settings say which)
                        let name = widgets::cut(ui, n.output.split(" (").next().unwrap_or_default(), heavy(15.0), width - 18.0);
                        ui.label(name);
                    });
                    for (what, value) in rows(n) {
                        let (r, _) = ui.allocate_exact_size(vec2(width, 19.0), Sense::hover());
                        ui.painter().text(r.left_center(), Align2::LEFT_CENTER, what, regular(14.0), c.quiet);
                        widgets::steady_at(ui.painter(), r.right_center(), Align2::RIGHT_CENTER, &value, &bold(14.0), c.text);
                    }
                    let (what, part) = bar(n.t);
                    ui.add_space(3.0);
                    widgets::progress(ui, part, &format!("{what} {:.0}%", part * 100.0), width);
                    if synth {
                        for (heading, lines) in timing(n.t) {
                            ui.add_space(3.0);
                            ui.label(egui::RichText::new(heading).font(bold(13.0)));
                            for l in lines { widgets::steady(ui, &l, regular(13.0), c.quiet); }
                        }
                    }
                });
        }).response.rect
    };
    let r = ui.interact(rect, id, Sense::CLICK);
    if r.clicked() { *mode = if *mode == StatsMode::Detailed { StatsMode::Compact } else { StatsMode::Detailed }; }
    r.on_hover_cursor(egui::CursorIcon::PointingHand);
    rect
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Pos2;

    #[test]
    fn the_bar_says_what_it_measures() {
        let mut t = PlayerTelemetry::default();
        (t.stats.synth_busy, t.stats.synth_wait) = (0.7, 0.3);
        let (label, f) = bar(&t);
        assert_eq!(label, "Sending");
        assert!((f - 0.4).abs() < 1e-6);
        t.svms = Some(svms::Stats { load_avg: 42.0, ..Default::default() });
        let (label, f) = bar(&t);
        assert_eq!(label, "Synth load");
        assert!((f - 0.42).abs() < 1e-6);
        t.svms = Some(svms::Stats { load_avg: 180.0, ..Default::default() });
        assert_eq!(bar(&t).1, 1.8, "it says so when it is over; the drawn bar ends at full");
    }

    #[test]
    fn late_starts_above_100_ms() { assert!(!is_late(100_000) && is_late(100_001)); }

    #[test]
    fn detailed_has_every_row() {
        let t = PlayerTelemetry { polyphony: 1204, peak_polyphony: 5310, ..Default::default() };
        let n = Now { t: &t, now_us: 61_000_000, duration_us: 60_000_000, fps: 60.0, output: "KDMAPI" };
        let rows = rows(&n);
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), ["Time", "Notes/s", "Sounding", "Most at once", "Played", "Skipped", "Lag", "FPS"]);
        assert_eq!(rows[0].1, "1:00 / 1:00", "never past the end");
        assert_eq!((rows[2].1.as_str(), rows[3].1.as_str()), ("1,204", "5,310"));
    }

    #[test]
    fn no_number_reaches_its_label() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::cjk::definitions(false));
        let t = PlayerTelemetry { nps: 999_999_999, skipped_nps: 999_999_999, polyphony: 99_999_999, peak_polyphony: 99_999_999, notes_played: 99_999_999_999, lag_us: 99_999_900, ..Default::default() };
        let long = 9 * 3_600_000_000 + 59 * 60_000_000 + 59_000_000;
        let _ = ctx.run(Default::default(), |ctx| for (what, value) in rows(&Now { t: &t, now_us: long, duration_us: long, fps: 9999.0, output: "" }) {
            let label = ctx.fonts(|f| f.layout_no_wrap(what.into(), regular(14.0), egui::Color32::WHITE).size().x);
            let both = label + widgets::steady_width(ctx, &value, &bold(14.0));
            assert!(both + 8.0 <= WIDTH - PAD.sum().x, "{what} {value}: {both}");
        });
    }

    #[test]
    fn clicking_the_card_switches_between_detailed_and_compact_and_scrolling_it_does_not() {
        use egui::{pos2, Event, Modifiers, MouseWheelUnit, PointerButton, RawInput};
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::cjk::definitions(false));
        let t = PlayerTelemetry { svms: Some(Default::default()), ..Default::default() };
        let mut mode = StatsMode::Detailed;
        // Less room than everything needs.
        let notes = Rect::from_min_size(Pos2::ZERO, vec2(500.0, 200.0));
        let run = |mode: &mut StatsMode, events: Vec<Event>| {
            let _ = ctx.run(RawInput { screen_rect: Some(notes), events, ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let n = Now { t: &t, now_us: 0, duration_us: 1, fps: 60.0, output: "SVMS" };
                    let card = show(ui, notes, &n, mode, true);
                    assert!(notes.shrink(13.9).contains_rect(card), "{card:?}");
                });
            });
        };
        let at = pos2(60.0, 60.0);
        run(&mut mode, vec![Event::PointerMoved(at)]);
        run(&mut mode, vec![Event::MouseWheel { unit: MouseWheelUnit::Point, delta: vec2(0.0, -50.0), modifiers: Modifiers::NONE }]);
        run(&mut mode, vec![]);
        assert!(mode == StatsMode::Detailed);
        for want in [StatsMode::Compact, StatsMode::Detailed] {
            let at = pos2(30.0, 30.0);
            for pressed in [true, false] { run(&mut mode, vec![Event::PointerMoved(at), Event::PointerButton { pos: at, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }]); }
            assert!(mode == want);
            run(&mut mode, vec![]);
        }
    }
}
