//! Timelines for the native main-window chrome. This state is UI-thread only.
use std::time::{Duration, Instant};

pub(super) const FRAME_MS: u32 = 16;
pub(super) const SHOW_MS: u32 = 320;
pub(super) const FOCUS_MS: u32 = 160;
pub(super) const CATEGORY_MS: u32 = 200;
pub(super) const RESULT_MS: u32 = 230;
pub(super) const BUTTON_MS: u32 = 105;
pub(super) const BUTTON_COUNT: usize = 13;

#[derive(Clone, Copy)]
pub(super) struct Timeline {
    start: Instant,
    duration: Duration,
}

impl Timeline {
    pub(super) fn new(start: Instant, milliseconds: u32) -> Self {
        Self {
            start,
            duration: Duration::from_millis(milliseconds.into()),
        }
    }

    pub(super) fn fraction(self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.start);
        (elapsed.as_secs_f32() / self.duration.as_secs_f32()).min(1.)
    }

    fn eased(self, now: Instant) -> f32 {
        let remainder = 1. - self.fraction(now);
        1. - remainder * remainder * remainder
    }

    fn finished(self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= self.duration
    }
}

#[derive(Clone, Copy)]
pub(super) struct Tween {
    timeline: Timeline,
    from: f32,
    to: f32,
}

impl Tween {
    pub(super) fn new(timeline: Timeline, from: f32, to: f32) -> Self {
        Self { timeline, from, to }
    }

    pub(super) fn value(self, now: Instant) -> f32 {
        self.from + (self.to - self.from) * self.timeline.eased(now)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Slide {
    timeline: Timeline,
    from: [i32; 2],
    to: [i32; 2],
}

impl Slide {
    pub(super) fn new(timeline: Timeline, from: [i32; 2], to: [i32; 2]) -> Self {
        Self { timeline, from, to }
    }

    pub(super) fn value(self, now: Instant) -> [i32; 2] {
        let progress = self.timeline.eased(now);
        std::array::from_fn(|i| {
            self.from[i] + ((self.to[i] - self.from[i]) as f32 * progress).round() as i32
        })
    }
}

#[derive(Default)]
struct ButtonMotion {
    target: Option<u8>,
    tween: Option<Tween>,
}

#[derive(Default)]
pub(super) struct Dirty {
    pub(super) show: bool,
    pub(super) focus: bool,
    pub(super) category: bool,
    pub(super) result: bool,
    pub(super) buttons: u16,
}

impl Dirty {
    pub(super) fn any(&self) -> bool {
        self.show || self.focus || self.category || self.result || self.buttons != 0
    }
}

#[derive(Default)]
pub(super) struct Motion {
    pub(super) system_enabled: bool,
    pub(super) revealed: bool,
    pub(super) query_focused: bool,
    pub(super) timer_running: bool,
    pub(super) frames: u32,
    pub(super) invalidations: u32,
    pub(super) paints: u32,
    pub(super) last_result: Option<u64>,
    pub(super) show: Option<Timeline>,
    pub(super) focus: Option<Tween>,
    pub(super) category: Option<Slide>,
    pub(super) result: Option<Timeline>,
    buttons: [ButtonMotion; BUTTON_COUNT],
}

impl Motion {
    pub(super) fn dirty(&self) -> Dirty {
        let mut buttons = 0;
        for (slot, button) in self.buttons.iter().enumerate() {
            if button.tween.is_some() {
                buttons |= 1 << slot;
            }
        }
        Dirty {
            show: self.show.is_some(),
            focus: self.focus.is_some(),
            category: self.category.is_some(),
            result: self.result.is_some(),
            buttons,
        }
    }

    pub(super) fn advance(&mut self, now: Instant) -> Dirty {
        let dirty = self.dirty();
        self.show = self.show.filter(|value| !value.finished(now));
        self.focus = self.focus.filter(|value| !value.timeline.finished(now));
        self.category = self.category.filter(|value| !value.timeline.finished(now));
        self.result = self.result.filter(|value| !value.finished(now));
        for button in &mut self.buttons {
            button.tween = button.tween.filter(|value| !value.timeline.finished(now));
        }
        dirty
    }

    pub(super) fn clear(&mut self) -> Dirty {
        let dirty = self.dirty();
        self.show = None;
        self.focus = None;
        self.category = None;
        self.result = None;
        self.buttons = Default::default();
        dirty
    }

    pub(super) fn button_level(&mut self, slot: usize, target: u8, now: Instant) -> (f32, bool) {
        let button = &mut self.buttons[slot];
        let previous = button.target.replace(target).unwrap_or(target);
        let started = previous != target;
        if started {
            let from = button
                .tween
                .map_or(f32::from(previous), |value| value.value(now));
            button.tween = Some(Tween::new(
                Timeline::new(now, BUTTON_MS),
                from,
                f32::from(target),
            ));
        }
        (
            button
                .tween
                .map_or(f32::from(target), |value| value.value(now)),
            started,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retarget_from_current_frame_and_stop_after_deadline() {
        let now = Instant::now();
        let middle = now + Duration::from_millis(45);
        let mut motion = Motion::default();
        assert_eq!(motion.button_level(0, 0, now), (0., false));
        assert_eq!(motion.button_level(0, 2, now), (0., true));
        let (before, _) = motion.button_level(0, 2, middle);
        assert!(before > 0. && before < 2.);
        assert_eq!(motion.button_level(0, 0, middle), (before, true));

        let started = Timeline::new(now, CATEGORY_MS);
        let current = Slide::new(started, [0, 40], [90, 160]).value(middle);
        motion.category = Some(Slide::new(
            Timeline::new(middle, CATEGORY_MS),
            current,
            [180, 245],
        ));
        assert_eq!(motion.category.unwrap().value(middle), current);
        let done = middle + Duration::from_millis(u64::from(CATEGORY_MS));
        let final_repaint = motion.advance(done);
        assert!(final_repaint.category && final_repaint.buttons == 1);
        assert!(!motion.dirty().any());
        assert_eq!(motion.button_level(0, 0, done), (0., false));
    }
}
