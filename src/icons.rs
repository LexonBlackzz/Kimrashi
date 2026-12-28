//! The interface's icons: drawn as lines, so they need no font and are sharp at any size.

use eframe::egui::{self, pos2, Color32, CornerRadius, Pos2, Rect, Shape, Stroke, StrokeKind};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Icon {
    Open, Play, Pause, Stop, Gear, More, Search, Minus, Plus, Down, Close, Minimize, Maximize, Restore, Film, Pulse, Eject, Shuffle, Image,
    Warning, Check, Download,
}

/// Draws `icon` into `rect` (a square). The coordinates below are on a grid of 24 by 24.
pub fn paint(p: &egui::Painter, icon: Icon, rect: Rect, color: Color32) {
    let s = rect.height() / 24.0;
    let at = |(x, y): (f32, f32)| pos2(rect.left() + x * s, rect.top() + y * s);
    let stroke = Stroke::new(1.9 * s, color);
    let points = |l: &[(f32, f32)]| l.iter().map(|&q| at(q)).collect::<Vec<Pos2>>();
    // Round ends and corners: egui cuts lines off square.
    let dots = |l: &[(f32, f32)]| for &q in l { p.circle_filled(at(q), 0.95 * s, color); };
    let line = |l: &[(f32, f32)]| { p.add(Shape::line(points(l), stroke)); dots(l); };
    let closed = |l: &[(f32, f32)]| { p.add(Shape::closed_line(points(l), stroke)); dots(l); };
    let fill = |l: &[(f32, f32)]| { p.add(Shape::convex_polygon(points(l), color, stroke)); };
    let square = |a, b, r: f32| p.rect_stroke(Rect::from_two_pos(at(a), at(b)), CornerRadius::same((r * s).round() as u8), stroke, StrokeKind::Middle);
    let block = |a, b, r: f32| p.rect_filled(Rect::from_two_pos(at(a), at(b)), CornerRadius::same((r * s).round() as u8), color);
    let ring = |c, r: f32| p.circle_stroke(at(c), r * s, stroke);
    match icon {
        Icon::Open => closed(&[(3.5, 5.5), (9.0, 5.5), (11.0, 8.0), (20.5, 8.0), (20.5, 19.0), (3.5, 19.0)]),
        Icon::Play => fill(&[(8.0, 5.5), (18.5, 12.0), (8.0, 18.5)]),
        Icon::Pause => { block((6.5, 5.0), (10.3, 19.0), 1.0); block((13.7, 5.0), (17.5, 19.0), 1.0); }
        Icon::Stop => { block((6.0, 6.0), (18.0, 18.0), 2.0); }
        Icon::Gear => {
            line(&[(4.0, 7.5), (12.4, 7.5)]); line(&[(17.6, 7.5), (20.0, 7.5)]); ring((15.0, 7.5), 2.6);
            line(&[(4.0, 16.5), (6.4, 16.5)]); line(&[(11.6, 16.5), (20.0, 16.5)]); ring((9.0, 16.5), 2.6);
        }
        Icon::More => for x in [5.0, 12.0, 19.0] { p.circle_filled(at((x, 12.0)), 1.7 * s, color); },
        Icon::Search => { ring((10.5, 10.5), 6.0); line(&[(15.0, 15.0), (20.0, 20.0)]); }
        Icon::Minus | Icon::Minimize => line(&[(5.0, 12.0), (19.0, 12.0)]),
        Icon::Plus => { line(&[(5.0, 12.0), (19.0, 12.0)]); line(&[(12.0, 5.0), (12.0, 19.0)]); }
        Icon::Down => line(&[(6.0, 9.0), (12.0, 15.0), (18.0, 9.0)]),
        Icon::Close => { line(&[(6.0, 6.0), (18.0, 18.0)]); line(&[(18.0, 6.0), (6.0, 18.0)]); }
        Icon::Maximize => { square((5.0, 5.0), (19.0, 19.0), 2.0); }
        Icon::Restore => { square((4.5, 8.5), (15.5, 19.5), 2.0); line(&[(9.0, 4.5), (19.5, 4.5), (19.5, 15.0)]); }
        Icon::Film => { square((3.0, 6.0), (15.0, 18.0), 2.5); closed(&[(15.0, 11.5), (20.5, 8.0), (20.5, 16.0), (15.0, 12.5)]); }
        Icon::Pulse => line(&[(3.0, 12.0), (7.0, 12.0), (10.0, 5.0), (14.0, 19.0), (17.0, 12.0), (21.0, 12.0)]),
        Icon::Eject => { closed(&[(12.0, 5.5), (19.0, 13.5), (5.0, 13.5)]); line(&[(5.0, 18.5), (19.0, 18.5)]); }
        Icon::Shuffle => {
            line(&[(4.0, 7.5), (7.0, 7.5), (15.5, 16.5), (20.0, 16.5)]); line(&[(4.0, 16.5), (7.0, 16.5), (15.5, 7.5), (20.0, 7.5)]);
            line(&[(17.5, 5.0), (20.0, 7.5), (17.5, 10.0)]); line(&[(17.5, 14.0), (20.0, 16.5), (17.5, 19.0)]);
        }
        Icon::Image => { square((4.0, 4.0), (20.0, 20.0), 2.5); line(&[(4.5, 16.0), (9.0, 11.5), (13.0, 15.5), (15.0, 13.5), (19.5, 18.0)]); }
        Icon::Warning => { closed(&[(12.0, 4.5), (20.5, 19.0), (3.5, 19.0)]); line(&[(12.0, 10.0), (12.0, 13.5)]); dots(&[(12.0, 16.3)]); }
        Icon::Check => line(&[(5.0, 12.5), (10.0, 17.5), (19.0, 7.0)]),
        Icon::Download => { line(&[(12.0, 4.0), (12.0, 15.0)]); line(&[(7.0, 10.5), (12.0, 15.5), (17.0, 10.5)]); line(&[(5.0, 19.5), (19.0, 19.5)]); }
    }
}
