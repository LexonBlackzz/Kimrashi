//! Watch mode: the notes fill the screen, and the bars lie over them only while the mouse moves.

use eframe::egui::Pos2;

/// Seconds that the bars stay after the mouse has moved.
const STAY: f64 = 2.0;
/// Points the mouse has to go to count: one lying on a desk can tremble.
const MOVE: f32 = 3.0;

#[derive(Default)]
pub struct Watch {
    pub on: bool,
    /// Whether Esc has something else to end first, as of the last frame.
    pub busy: bool,
    /// Whether the bars showed in the last frame.
    pub shown: bool,
    /// Whether the screen is asked to stay on.
    pub keeps_screen: bool,
    awake_until: f64,
    /// Where the mouse was when it last counted as moved.
    mouse: Option<Pos2>,
    was_fullscreen: bool,
}

impl Watch {
    pub fn set(&mut self, on: bool, now: f64) {
        self.on = on;
        self.awake_until = now + STAY;
    }

    /// Asks the system to keep the screen on, or no longer: nobody touches the mouse while watching.
    // ponytail: Windows only; elsewhere the screen goes dark as the system is set. D-Bus's idle inhibitor when Linux users miss it.
    pub fn keep_screen(&mut self, on: bool) {
        if self.keeps_screen == on { return; }
        self.keeps_screen = on;
        #[cfg(windows)]
        {
            use winapi::um::winnt::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
            // SAFETY: takes only flags. It holds for this thread until told otherwise, or until the thread ends.
            unsafe { winapi::um::winbase::SetThreadExecutionState(if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS }); }
        }
    }

    /// What the window says of itself: one that is taken out of fullscreen by the system is no longer watched.
    pub fn window(&mut self, fullscreen: bool) {
        if self.was_fullscreen && !fullscreen { self.on = false; }
        self.was_fullscreen = fullscreen;
    }

    /// Whether the bars show in this frame. `stirred`: a click or the wheel. `held`: something keeps them.
    pub fn bars(&mut self, now: f64, mouse: Option<Pos2>, stirred: bool, held: bool) -> bool {
        let moved = mouse.is_some_and(|m| self.mouse.is_none_or(|was| was.distance(m) >= MOVE));
        if moved { self.mouse = mouse; }
        if moved || stirred { self.awake_until = now + STAY; }
        self.shown = !self.on || held || now < self.awake_until;
        self.shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::pos2;

    #[test]
    fn bars_hide_after_two_seconds() {
        let mut w = Watch::default();
        assert!(w.bars(0.0, None, false, false) && w.bars(99.0, None, false, false), "without watch mode they always show");
        w.set(true, 100.0);
        assert!(w.bars(101.9, None, false, false) && !w.bars(102.1, None, false, false));
        assert!(w.bars(160.0, None, false, true) && !w.bars(160.1, None, false, false), "held, and no longer");
        assert!(w.bars(170.0, None, true, false) && w.bars(171.9, None, false, false) && !w.bars(172.1, None, false, false), "a click");
        w.set(false, 180.0);
        assert!(w.bars(999.0, None, false, false));
    }

    #[test]
    fn a_jittery_mouse_is_no_movement() {
        let mut w = Watch::default();
        w.set(true, 0.0);
        w.bars(0.0, Some(pos2(500.0, 500.0)), false, false);
        for k in 180..480 {
            assert!(!w.bars(k as f64 / 60.0, Some(pos2(500.0 + (k % 2) as f32, 500.0)), false, false));
        }
        let shown: Vec<bool> = (1..=4).map(|k| w.bars(9.0 + k as f64 / 60.0, Some(pos2(500.0 + k as f32, 500.0)), false, false)).collect();
        assert_eq!(shown, [false, false, true, true]);
    }
}
