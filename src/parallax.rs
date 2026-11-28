//! Parallax: no keyboard, a playhead in the middle, and every source track at its own speed.
//! Speeds snap to `STEPS` steps. Each step culls its own notes (see `VisibleNotes`), so the
//! culling shortcuts stay correct, and is drawn as one layer with its own speed.

use std::sync::Arc;
use crate::{build_note_instances, gpu, parser::{Record, TrackReader}, render_tracks_in, song::SongData, VisibleNotes, VisualSong};

/// Speed steps: tracks on the same step move together and are culled together.
pub const STEPS: usize = 64;
/// `track_steps` for a track with no notes: it is in no layer.
pub const NO_STEP: u8 = u8::MAX;

/// Speed step for each packed track, by its source track's rank among the source tracks with
/// notes (first = step 0 = nearest; `NO_STEP` for a track without notes, such as a conductor
/// track), and how many steps there are (one per source track with notes, up to `STEPS`).
pub fn track_steps(song: &SongData) -> (Vec<u8>, usize) {
    let midi = &song.midi;
    // A note track stops at its first note, and a track without notes is short.
    let has_notes: Vec<bool> = (0..midi.tracks.len()).map(|i| {
        let mut reader = TrackReader::default();
        std::iter::from_fn(|| reader.next(midi.track(i))).any(|(_, r)| matches!(r, Record::Note { .. }))
    }).collect();
    let mut distinct: Vec<u32> = midi.track_origin.iter().zip(&has_notes).filter(|(_, &n)| n).map(|(&o, _)| o).collect();
    distinct.sort_unstable();
    distinct.dedup();
    let n = distinct.len();
    let steps = n.min(STEPS);
    let step = |origin: u32| match distinct.binary_search(&origin) {
        Ok(rank) if n > 1 => ((rank * (steps - 1) + (n - 1) / 2) / (n - 1)) as u8,
        Ok(_) => 0,
        Err(_) => NO_STEP,
    };
    (midi.track_origin.iter().map(|&o| step(o)).collect(), steps)
}

/// 1.0 for the nearest step, `far` for the farthest, linear between.
pub fn step_speed(step: usize, steps: usize, far: f32) -> f32 {
    if steps <= 1 { 1.0 } else { 1.0 - (1.0 - far) * step as f32 / (steps - 1) as f32 }
}

struct Layer {
    visible: VisibleNotes,
    instances: Arc<gpu::InstanceRing>,
    speed: f32,
}

/// Every speed step's notes, nearest first.
#[derive(Default)]
pub struct Parallax {
    /// What the layers were built for: the song, far speed and "Hide covered notes".
    built: Option<(Arc<SongData>, f32, (bool, u32))>,
    layers: Vec<Layer>,
}

impl Parallax {
    /// Drops every layer (stopping their decode workers).
    pub fn clear(&mut self) { *self = Self::default(); }

    /// Advances and builds every layer for this frame, nearest first, and returns what to draw.
    /// `span_s`: the note speed (seconds from the edge to the playhead for the nearest layer);
    /// `time_px`: pixels along the time axis; `max_instances`: the cap over all layers (0 = none);
    /// `piano_layout`: sharps' columns overlap the naturals, so sharps draw on top.
    #[allow(clippy::too_many_arguments)]
    pub fn frame(&mut self, song: &VisualSong, now_us: u64, duration_us: u64, span_s: f32, far: f32,
        time_px: u32, flat_mode: u32, collapse: bool, row_mode: u32, max_instances: usize, piano_layout: bool) -> Vec<gpu::LayerDraw>
    {
        let far = far.clamp(0.1, 1.0); // a hand-edited settings file can hold anything
        let current = self.built.as_ref().is_some_and(|(s, f, c)| Arc::ptr_eq(s, &song.data) && *f == far && *c == (collapse, row_mode));
        if !current {
            let (steps, count) = track_steps(&song.data);
            self.layers = (0..count).map(|k| {
                let members: Vec<bool> = steps.iter().map(|&s| s as usize == k).collect();
                let mut visible = VisibleNotes::default();
                visible.set_collapse(collapse);
                visible.row_mode = row_mode;
                visible.set_max_instances(0); // the cap is applied across layers below
                visible.set_tracks(Some(render_tracks_in(&song.data, &members).into()));
                Layer { visible, instances: Arc::new(gpu::InstanceRing::default()), speed: step_speed(k, count, far) }
            }).collect();
            self.built = Some((song.data.clone(), far, (collapse, row_mode)));
        }
        let count = self.layers.len();
        let mut used = 0;
        let mut out = Vec::new();
        for (k, layer) in self.layers.iter_mut().enumerate() {
            if max_instances > 0 && used >= max_instances { break; } // far layers go first
            // The layer shows [now - half, now + half]; its time origin is the left edge. Near the
            // song's start the edge is before 0: the origin stays at 0 and `time_shift` moves the notes.
            let half_us = (span_s.max(0.01) / layer.speed * 1e6) as u64;
            let origin = now_us.saturating_sub(half_us);
            let time_shift = (half_us - (now_us - origin)) as f32 / 1e6;
            let window_end = now_us.saturating_add(half_us).min(duration_us.max(now_us));
            let height_time = 2.0 * half_us as f32 / 1e6;
            // ponytail: near the start, pixel culling maps rows from the clamped origin, up to
            // `time_shift` off; it only picks which overlapping notes survive for those seconds.
            layer.visible.set_snap(Some(crate::RowGrid::new(height_time, time_px, row_mode)), false);
            layer.visible.advance(&song.data, origin, window_end, 2 * half_us / time_px.max(1) as u64);
            build_note_instances(song, &mut layer.visible, origin, window_end, height_time, time_px, piano_layout, crate::Perspective::OFF, &mut layer.instances);
            if max_instances > 0 && used + layer.instances.len() > max_instances {
                Arc::make_mut(&mut layer.instances).cap(max_instances - used, origin, piano_layout);
            }
            used += layer.instances.len();
            let depth = 1.0 / count as f32;
            out.push(gpu::LayerDraw { instances: layer.instances.clone(), view: gpu::NoteView {
                height_time, now_us: origin, time_shift, direction_sign: -1.0, flat_mode, horizontal: true, playhead: 0.5,
                brightness: 1.0 - 0.3 * k as f32 / (count - 1).max(1) as f32, depth: [k as f32 * depth, depth], perspective_far: 0.0, perspective_near: 0.0, block_height: 0.0, row_mode,
            } });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parser, VisibleNotes};

    fn song_from_bodies(bodies: &[Vec<u8>]) -> VisualSong {
        let mut file = b"MThd\0\0\0\x06\0\x01".to_vec();
        file.extend_from_slice(&(bodies.len() as u16).to_be_bytes());
        file.extend_from_slice(&480u16.to_be_bytes());
        for body in bodies {
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(body.len() as u32).to_be_bytes());
            file.extend_from_slice(body);
        }
        let midi = parser::MidiFile::parse_stream(Box::new(parser::Plain(std::io::Cursor::new(file))), 127,
            &parser::Progress::default()).unwrap();
        VisualSong::new(SongData::from_midi(String::new(), midi, Default::default()))
    }

    /// Each track holds `keys[track]` from 0 s to 4 s (120 BPM), on channel `track % 16`.
    fn song(keys: &[&[u8]]) -> VisualSong {
        song_from_bodies(&keys.iter().enumerate().map(|(t, keys)| {
            let ch = t as u8 % 16;
            let mut body = Vec::new();
            for &k in *keys { body.extend_from_slice(&[0, 0x90 | ch, k, 100]); }
            for (i, &k) in keys.iter().enumerate() {
                body.extend_from_slice(if i == 0 { &[0x9e, 0][..] } else { &[0][..] });
                body.extend_from_slice(&[0x80 | ch, k, 0]);
            }
            body.extend_from_slice(&[0, 0xff, 0x2f, 0]);
            body
        }).collect::<Vec<_>>())
    }

    #[test]
    fn steps_spread_tracks_near_to_far() {
        let (steps, count) = track_steps(&song(&[&[60], &[61], &[62]]).data);
        assert_eq!((steps, count), (vec![0, 1, 2], 3));
        assert_eq!((step_speed(0, 3, 0.3), step_speed(2, 3, 0.3)), (1.0, 0.3));
        assert_eq!(track_steps(&song(&[&[60]]).data).1, 1);
        assert_eq!(step_speed(0, 1, 0.3), 1.0);
        let keys: Vec<[u8; 1]> = (0..200).map(|t| [30 + (t % 60) as u8]).collect();
        let (steps, count) = track_steps(&song(&keys.iter().map(|k| &k[..]).collect::<Vec<_>>()).data);
        assert_eq!((count, steps[0], steps[199]), (STEPS, 0, 63));
        assert!(steps.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn identical_tracks_on_different_steps_both_draw() {
        // Tracks 0 and 1 are identical; track 2 starts a tick later.
        let bodies: Vec<_> = [0, 0, 1].iter().map(|&d| vec![d, 0x90, 60, 100, 0x9e, 0, 0x80, 60, 0, 0, 0xff, 0x2f, 0]).collect();
        let song = song_from_bodies(&bodies);
        assert_eq!(crate::render_tracks(&song.data), [false, true, true]);
        assert_eq!(crate::render_tracks_in(&song.data, &[true, false, true]), [true, false, true]);
        assert_eq!(crate::render_tracks_in(&song.data, &[true, false, false]), [true, false, false]);
        assert_eq!(crate::render_tracks_in(&song.data, &[true, true, false]), [false, true, false]);
    }

    #[test]
    fn a_masked_layer_only_decodes_its_tracks() {
        let song = song(&[&[60], &[61], &[62]]);
        let mut visible = VisibleNotes::default();
        visible.set_tracks(Some(Arc::from([false, true, false])));
        visible.advance(&song.data, 0, 2_000_000, 1000);
        let tracks: Vec<_> = visible.window.iter().map(|n| n.track).collect();
        assert!(!tracks.is_empty() && tracks.iter().all(|&t| t == 1), "{tracks:?}");
    }

    #[test]
    fn layer_windows_scale_with_speed_and_survive_song_start() {
        let song = song(&[&[60], &[61], &[62]]);
        let mut parallax = Parallax::default();
        let layers = parallax.frame(&song, 2_000_000, 4_000_000, 1.0, 0.5, 600, 1, true, 1, 1 << 20, false);
        assert_eq!(layers.len(), 3);
        assert_eq!((layers[0].view.height_time, layers[0].view.now_us), (2.0, 1_000_000));
        assert_eq!((layers[2].view.height_time, layers[2].view.now_us, layers[2].view.time_shift), (4.0, 0, 0.0));
        assert!(layers[0].view.depth[0] < layers[2].view.depth[0] && layers[0].view.brightness > layers[2].view.brightness);
        let layers = Parallax::default().frame(&song, 500_000, 4_000_000, 1.0, 0.5, 600, 1, true, 1, 1 << 20, false);
        assert_eq!((layers[2].view.now_us, layers[2].view.time_shift), (0, 1.5));
    }

    #[test]
    fn cap_drops_far_layers_first() {
        let song = song(&[&[60, 64, 67], &[61], &[62]]);
        let layers = Parallax::default().frame(&song, 1_000_000, 4_000_000, 1.0, 0.5, 600, 1, true, 1, 2, false);
        assert_eq!(layers.len(), 1);
        assert_eq!((layers[0].view.depth[0], layers[0].instances.len()), (0.0, 2));
    }
    /// `tracks` tracks of 24 half-second notes in a row (12 s), track t on key 60 + t.
    fn sequence(tracks: u8) -> VisualSong {
        song_from_bodies(&(0..tracks).map(|t| {
            let mut body = Vec::new();
            for _ in 0..24 { body.extend_from_slice(&[0, 0x90 | t, 60 + t, 100, 0x83, 0x60, 0x80 | t, 60 + t, 0]); }
            body.extend_from_slice(&[0, 0xff, 0x2f, 0]);
            body
        }).collect::<Vec<_>>())
    }

    #[test]
    fn seeking_back_resets_every_layer() {
        let song = sequence(3);
        let mut parallax = Parallax::default();
        parallax.frame(&song, 10_000_000, 12_000_000, 1.0, 0.5, 600, 1, true, 1, 1 << 20, false);
        let layers = parallax.frame(&song, 2_000_000, 12_000_000, 1.0, 0.5, 600, 1, true, 1, 1 << 20, false);
        for (layer, draw) in parallax.layers.iter().zip(&layers) {
            let (lo, hi) = (draw.view.now_us, draw.view.now_us + (draw.view.height_time * 1e6) as u64);
            let notes: Vec<_> = layer.visible.window.iter().filter(|n| n.end_us > lo).map(|n| (n.start_us, n.end_us)).collect();
            assert!(!notes.is_empty() && notes.iter().all(|&(s, _)| s < hi + 1_000_000), "{lo}..{hi}: {notes:?}");
        }
    }
    #[test]
    fn a_conductor_track_takes_no_speed_step() {
        let tempo_only = vec![0, 0xff, 0x51, 3, 0x07, 0xa1, 0x20, 0, 0xff, 0x2f, 0];
        let note = |k: u8| vec![0, 0x90, k, 100, 0x9e, 0, 0x80, k, 0, 0, 0xff, 0x2f, 0];
        let song = song_from_bodies(&[tempo_only, note(60), note(61), note(62)]);
        let (steps, count) = track_steps(&song.data);
        assert_eq!(count, 3, "{steps:?}");
        assert_eq!(steps.iter().filter(|&&s| s != NO_STEP).copied().collect::<Vec<_>>(), [0, 1, 2]);
    }

    #[test]
    fn piano_layout_draws_sharps_over_naturals() {
        // A sharp, then a newer natural beside it (their columns overlap in the piano layout).
        let body = vec![0, 0x90, 61, 100, 0x81, 0x70, 0x90, 60, 100, 0x9e, 0, 0x80, 61, 0, 0, 0x80, 60, 0, 0, 0xff, 0x2f, 0];
        let song = song_from_bodies(&[body]);
        let keys = |piano| {
            let layers = Parallax::default().frame(&song, 1_000_000, 8_000_000, 1.0, 0.5, 600, 1, true, 1, 1 << 20, piano);
            layers[0].instances.iter().map(|n| n.key_color & 0x7f).collect::<Vec<_>>()
        };
        assert_eq!(keys(false), [60, 61], "newest first");
        assert_eq!(keys(true), [61, 60], "sharps first");
    }

    #[test]
    fn closing_the_song_lets_go_of_it() {
        let song = sequence(3);
        let (mut visible, mut parallax) = (VisibleNotes::default(), Parallax::default());
        parallax.frame(&song, 1_000_000, 12_000_000, 1.0, 0.5, 600, 1, true, 1, 1 << 20, false);
        crate::drop_song_views(&mut visible, &mut parallax);
        // Decode workers exit on their own after being told to stop.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while Arc::strong_count(&song.data) > 1 && std::time::Instant::now() < deadline { std::thread::yield_now(); }
        assert_eq!(Arc::strong_count(&song.data), 1);
    }
    #[test]
    fn a_far_speed_out_of_range_is_clamped() {
        let song = song(&[&[60], &[61]]);
        let layers = Parallax::default().frame(&song, 2_000_000, 4_000_000, 1.0, 0.0, 600, 1, true, 1, 1 << 20, false);
        assert!((layers[1].view.height_time - 20.0).abs() < 1e-3, "far 0 acts as 0.1: {}", layers[1].view.height_time);
    }
}
