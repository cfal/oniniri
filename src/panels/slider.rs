//! Pure value mapping and state transitions for slider rows.

use std::time::{Duration, Instant};

#[cfg(test)]
use crate::model::Row;
use crate::model::{Command, Service};

/// How long a local slider value may wait for the authoritative state to
/// confirm it before the control reverts to the panel's value.
pub(crate) const CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn normalize_range(min: i32, max: i32) -> (i32, i32) {
    if max < min { (max, min) } else { (min, max) }
}

pub(crate) fn clamp_value(value: i32, min: i32, max: i32) -> i32 {
    let (lo, hi) = normalize_range(min, max);
    value.clamp(lo, hi)
}

/// Convert a pointer x coordinate inside `[left, left + width]` into a
/// rounded value within the slider range. Positions outside the track clamp
/// to its ends; a zero-width track yields the minimum.
pub(crate) fn value_from_x(x: f32, left: f32, width: f32, min: i32, max: i32) -> i32 {
    let (lo, hi) = normalize_range(min, max);
    if hi == lo || width <= 0.0 || !width.is_finite() {
        return lo;
    }
    let fraction = ((f64::from(x) - f64::from(left)) / f64::from(width)).clamp(0.0, 1.0);
    let raw = lo as f64 + fraction * (hi as f64 - lo as f64);
    // Nudge values that land mathematically on .5 but slightly below in
    // binary floating point before rounding.
    let rounded = (raw + 1e-9).round() as i64;
    rounded.clamp(lo as i64, hi as i64) as i32
}

/// Fraction of the track filled for `value` in `0.0..=1.0`.
pub(crate) fn fraction_from_value(value: i32, min: i32, max: i32) -> f32 {
    let (lo, hi) = normalize_range(min, max);
    if hi == lo {
        return 0.0;
    }
    let value = clamp_value(value, lo, hi);
    (value as f64 - lo as f64) as f32 / (hi as f64 - lo as f64) as f32
}

pub(crate) fn command_with_value(command: &Command, value: i32) -> Command {
    let mut next = command.clone();
    next.value = value;
    next
}

pub(crate) fn keyboard_adjust(value: i32, key: &str, min: i32, max: i32) -> Option<i32> {
    let (lo, hi) = normalize_range(min, max);
    let current = clamp_value(value, lo, hi);
    let page_step = (((hi as i64 - lo as i64) / 10).max(1)) as i32;
    let next = match key {
        "left" | "down" => current.saturating_sub(1),
        "right" | "up" => current.saturating_add(1),
        "home" => lo,
        "end" => hi,
        "pageup" => current.saturating_add(page_step),
        "pagedown" => current.saturating_sub(page_step),
        _ => return None,
    };
    Some(clamp_value(next, lo, hi))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SliderIdentity {
    label: String,
    service: Service,
    verb: String,
    target: String,
    input: String,
    min: i32,
    max: i32,
}

impl SliderIdentity {
    pub fn from_row(label: &str, command: &Command, min: i32, max: i32) -> Self {
        Self {
            label: label.to_string(),
            service: command.service,
            verb: command.verb.clone(),
            target: command.target.clone(),
            input: command.input.clone(),
            min,
            max,
        }
    }

    #[cfg(test)]
    pub fn from_row_ref(row: &Row) -> Option<Self> {
        match row {
            Row::Slider {
                label,
                min,
                max,
                command,
                ..
            } => Some(Self::from_row(label, command, *min, *max)),
            _ => None,
        }
    }
}

/// Whether an active drag handle still refers to the same row and route.
pub(crate) fn active_drag_matches(
    active: Option<&(usize, SliderIdentity)>,
    row_ix: usize,
    identity: &SliderIdentity,
) -> bool {
    active.is_some_and(|(active_ix, active_identity)| {
        *active_ix == row_ix && active_identity == identity
    })
}

/// Local state of one slider row, preserved across panel state updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SliderModel {
    pub identity: SliderIdentity,
    pub dragging: bool,
    pub drag_value: Option<i32>,
    pub pending_value: Option<i32>,
    pub pending_deadline: Option<Instant>,
    pub last_row_value: i32,
}

impl SliderModel {
    pub fn new(identity: SliderIdentity, row_value: i32) -> Self {
        Self {
            identity,
            dragging: false,
            drag_value: None,
            pending_value: None,
            pending_deadline: None,
            last_row_value: row_value,
        }
    }

    fn clear_pending(&mut self) {
        self.pending_value = None;
        self.pending_deadline = None;
    }

    fn pending_expired_at(&self, now: Instant) -> bool {
        self.pending_deadline
            .is_some_and(|deadline| now >= deadline)
    }

    pub fn pending_deadline(&self) -> Option<Instant> {
        self.pending_deadline
    }

    /// Apply a state update from the panel. An active drag keeps its local
    /// value. A pending local value survives updates that still carry the old
    /// authoritative value only until its confirmation deadline; it yields
    /// immediately as soon as the authoritative value changes or catches up.
    pub fn sync_value_at(&mut self, row_value: i32, now: Instant) {
        if row_value != self.last_row_value {
            self.last_row_value = row_value;
            self.clear_pending();
        } else if self.pending_value == Some(row_value) || self.pending_expired_at(now) {
            self.clear_pending();
        }
    }

    #[cfg(test)]
    pub fn sync_value(&mut self, row_value: i32) {
        self.sync_value_at(row_value, Instant::now());
    }

    pub fn display_value_at(&self, row_value: i32, min: i32, max: i32, now: Instant) -> i32 {
        if self.dragging {
            clamp_value(self.drag_value.unwrap_or(row_value), min, max)
        } else if let Some(value) = self.pending_value
            && !self.pending_expired_at(now)
        {
            clamp_value(value, min, max)
        } else {
            clamp_value(row_value, min, max)
        }
    }

    pub fn display_value(&self, row_value: i32, min: i32, max: i32) -> i32 {
        self.display_value_at(row_value, min, max, Instant::now())
    }

    pub fn begin_drag(&mut self, value: i32) {
        self.dragging = true;
        self.drag_value = Some(value);
        self.clear_pending();
    }

    pub fn drag_to(&mut self, value: i32) {
        if self.dragging {
            self.drag_value = Some(value);
        }
    }

    pub fn cancel_drag(&mut self) {
        self.dragging = false;
        self.drag_value = None;
    }

    /// Finish a drag and return the committed value, if a drag was active.
    pub fn finish_drag_at(&mut self, now: Instant) -> Option<i32> {
        if !self.dragging {
            return None;
        }
        self.dragging = false;
        let value = self.drag_value.take();
        if let Some(value) = value {
            self.pending_value = Some(value);
            self.pending_deadline = Some(now + CONFIRM_TIMEOUT);
        }
        value
    }

    #[cfg(test)]
    pub fn finish_drag(&mut self) -> Option<i32> {
        self.finish_drag_at(Instant::now())
    }

    /// Record a keyboard adjustment locally until the authoritative update
    /// arrives or the confirmation deadline passes.
    pub fn set_pending_at(&mut self, value: i32, now: Instant) {
        self.pending_value = Some(value);
        self.pending_deadline = Some(now + CONFIRM_TIMEOUT);
    }

    #[cfg(test)]
    pub fn set_pending(&mut self, value: i32) {
        self.set_pending_at(value, Instant::now());
    }

    /// Drop an unconfirmed pending value once its deadline has expired.
    pub fn expire_pending_at(&mut self, now: Instant) -> bool {
        if self.pending_value.is_some() && self.pending_expired_at(now) {
            self.clear_pending();
            true
        } else {
            false
        }
    }

    pub fn expire_pending(&mut self) -> bool {
        self.expire_pending_at(Instant::now())
    }

    /// Cancel any active drag (for example when the panel changes).
    pub fn reset(&mut self) {
        self.dragging = false;
        self.drag_value = None;
        self.clear_pending();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> Command {
        Command::new(Service::Audio, "set-volume", "sink")
    }

    #[test]
    fn pointer_mapping_clamps_and_rounds() {
        assert_eq!(value_from_x(0.0, 0.0, 200.0, 0, 100), 0);
        assert_eq!(value_from_x(200.0, 0.0, 200.0, 0, 100), 100);
        assert_eq!(value_from_x(100.0, 0.0, 200.0, 0, 100), 50);
        assert_eq!(value_from_x(-50.0, 0.0, 200.0, 0, 100), 0);
        assert_eq!(value_from_x(500.0, 0.0, 200.0, 0, 100), 100);
        assert_eq!(value_from_x(50.0, 0.0, 200.0, 0, 100), 25);
        assert_eq!(value_from_x(51.0, 0.0, 200.0, 0, 100), 26);
        assert_eq!(value_from_x(0.0, 10.0, 0.0, 0, 100), 0);
        assert_eq!(value_from_x(0.0, 0.0, 10.0, 7, 7), 7);
        // Non-percentage ranges work too.
        assert_eq!(value_from_x(150.0, 100.0, 200.0, -50, 50), -25);
    }

    #[test]
    fn fraction_matches_range() {
        assert_eq!(fraction_from_value(0, 0, 100), 0.0);
        assert_eq!(fraction_from_value(100, 0, 100), 1.0);
        assert_eq!(fraction_from_value(50, 0, 100), 0.5);
        assert_eq!(fraction_from_value(150, 0, 100), 1.0);
        assert_eq!(fraction_from_value(-10, 0, 100), 0.0);
        assert_eq!(fraction_from_value(5, 5, 5), 0.0);
        assert_eq!(fraction_from_value(25, 100, 0), 0.25);
    }

    #[test]
    fn clamp_handles_normal_and_reversed_ranges() {
        assert_eq!(clamp_value(120, 0, 100), 100);
        assert_eq!(clamp_value(-5, 0, 100), 0);
        assert_eq!(clamp_value(60, 100, 0), 60);
        assert_eq!(clamp_value(120, 100, 0), 100);
    }

    #[test]
    fn command_copy_sets_only_value() {
        let base = Command {
            epoch: 0,
            service: Service::Audio,
            verb: "set-volume".into(),
            target: "sink".into(),
            value: 10,
            input: String::new(),
        };
        let next = command_with_value(&base, 42);
        assert_eq!(next.value, 42);
        assert_eq!(next.verb, "set-volume");
        assert_eq!(next.target, "sink");
        assert_eq!(base.value, 10);
    }

    #[test]
    fn keyboard_adjust_steps_and_clamps() {
        assert_eq!(keyboard_adjust(50, "left", 0, 100), Some(49));
        assert_eq!(keyboard_adjust(50, "right", 0, 100), Some(51));
        assert_eq!(keyboard_adjust(50, "down", 0, 100), Some(49));
        assert_eq!(keyboard_adjust(50, "up", 0, 100), Some(51));
        assert_eq!(keyboard_adjust(50, "home", 0, 100), Some(0));
        assert_eq!(keyboard_adjust(50, "end", 0, 100), Some(100));
        assert_eq!(keyboard_adjust(50, "pageup", 0, 100), Some(60));
        assert_eq!(keyboard_adjust(50, "pagedown", 0, 100), Some(40));
        assert_eq!(keyboard_adjust(0, "left", 0, 100), Some(0));
        assert_eq!(keyboard_adjust(100, "right", 0, 100), Some(100));
        assert_eq!(keyboard_adjust(1, "pageup", 0, 3), Some(2));
        assert_eq!(keyboard_adjust(50, "a", 0, 100), None);
    }

    #[test]
    fn drag_preserves_local_value_across_updates() {
        let identity = SliderIdentity::from_row("Volume", &command(), 0, 100);
        let mut model = SliderModel::new(identity, 20);
        assert_eq!(model.display_value(20, 0, 100), 20);

        model.begin_drag(30);
        model.drag_to(70);
        // A state update during the drag must not move the knob.
        model.sync_value(25);
        assert_eq!(model.display_value(25, 0, 100), 70);
        assert_eq!(model.finish_drag(), Some(70));
        assert_eq!(model.display_value(25, 0, 100), 70);

        // The next authoritative update replaces the pending value.
        model.sync_value(68);
        assert_eq!(model.display_value(68, 0, 100), 68);
        assert_eq!(model.finish_drag(), None);
    }

    #[test]
    fn keyboard_pending_value_is_replaced_by_sync() {
        let identity = SliderIdentity::from_row("Volume", &command(), 0, 100);
        let mut model = SliderModel::new(identity, 20);
        model.set_pending(21);
        // An unrelated update that still carries the old value does not erase
        // the local adjustment immediately.
        model.sync_value(20);
        assert_eq!(model.display_value(20, 0, 100), 21);
        // The authoritative value catches up and clears the pending state.
        model.sync_value(21);
        assert_eq!(model.display_value(21, 0, 100), 21);
        assert_eq!(model.pending_value, None);

        // A different authoritative value also wins over a pending local one.
        model.set_pending(90);
        assert_eq!(model.display_value(21, 0, 100), 90);
        model.sync_value(40);
        assert_eq!(model.display_value(40, 0, 100), 40);
        assert_eq!(model.pending_value, None);
    }

    #[test]
    fn rejected_pending_value_reverts_after_bounded_deadline() {
        let t0 = Instant::now();
        let identity = SliderIdentity::from_row("Volume", &command(), 0, 100);
        let mut model = SliderModel::new(identity, 20);
        model.begin_drag(80);
        assert_eq!(model.finish_drag_at(t0), Some(80));
        let deadline = t0 + CONFIRM_TIMEOUT;
        assert_eq!(model.pending_deadline(), Some(deadline));

        let before = deadline - Duration::from_millis(1);
        assert_eq!(model.display_value_at(20, 0, 100, before), 80);
        // A failed write reports the old value 20 before the deadline. The
        // pending 80 is still shown until the bounded deadline expires.
        model.sync_value_at(20, before);
        assert_eq!(model.pending_value, Some(80));
        assert_eq!(model.display_value_at(20, 0, 100, before), 80);

        // At the deadline the control reverts to authoritative 20 even if no
        // timer or state update has run yet.
        assert_eq!(model.display_value_at(20, 0, 100, deadline), 20);
        assert!(model.expire_pending_at(deadline));
        assert_eq!(model.pending_value, None);
        assert_eq!(model.pending_deadline(), None);
        assert!(!model.expire_pending_at(deadline));
    }

    #[test]
    fn failed_sync_after_deadline_clears_pending() {
        let t0 = Instant::now();
        let identity = SliderIdentity::from_row("Volume", &command(), 0, 100);
        let mut model = SliderModel::new(identity, 20);
        model.begin_drag(80);
        assert_eq!(model.finish_drag_at(t0), Some(80));
        model.sync_value_at(20, t0 + CONFIRM_TIMEOUT + Duration::from_millis(1));
        assert_eq!(model.pending_value, None);
        assert_eq!(model.display_value(20, 0, 100), 20);

        // A successful confirmation before the deadline is accepted too.
        let mut confirmed =
            SliderModel::new(SliderIdentity::from_row("Volume", &command(), 0, 100), 20);
        confirmed.begin_drag(80);
        assert_eq!(confirmed.finish_drag_at(t0), Some(80));
        confirmed.sync_value_at(80, t0 + Duration::from_millis(50));
        assert_eq!(confirmed.pending_value, None);
        assert_eq!(confirmed.display_value(80, 0, 100), 80);
    }

    #[test]
    fn identity_tracks_command_route_and_range_but_not_value() {
        let base = command();
        let mut a = base.clone();
        a.value = 10;
        let mut b = base.clone();
        b.value = 90;
        assert_eq!(
            SliderIdentity::from_row("Volume", &a, 0, 100),
            SliderIdentity::from_row("Volume", &b, 0, 100)
        );
        assert_ne!(
            SliderIdentity::from_row("Volume", &a, 0, 100),
            SliderIdentity::from_row("Volume", &a, 0, 50)
        );
        let mut different_target = base.clone();
        different_target.target = "other".into();
        assert_ne!(
            SliderIdentity::from_row("Volume", &base, 0, 100),
            SliderIdentity::from_row("Volume", &different_target, 0, 100)
        );
        // Audio carries the selected device name in command.input; changing
        // the route must invalidate the control and cancel local drag state.
        let mut speakers = base.clone();
        speakers.input = "Speakers".into();
        let mut headphones = base.clone();
        headphones.input = "Headphones".into();
        let speakers_id = SliderIdentity::from_row("Output", &speakers, 0, 100);
        let headphones_id = SliderIdentity::from_row("Output", &headphones, 0, 100);
        assert_ne!(speakers_id, headphones_id);

        let mut old_model = SliderModel::new(speakers_id.clone(), 50);
        old_model.begin_drag(80);
        let active = Some((0usize, speakers_id.clone()));
        assert!(active_drag_matches(active.as_ref(), 0, &speakers_id));
        assert!(!active_drag_matches(active.as_ref(), 0, &headphones_id));
        assert!(!active_drag_matches(active.as_ref(), 1, &speakers_id));
        assert!(!active_drag_matches(None, 0, &speakers_id));

        let replacement = SliderModel::new(headphones_id, 50);
        assert!(!replacement.dragging);
        assert_eq!(replacement.pending_value, None);
        assert_eq!(replacement.display_value(50, 0, 100), 50);

        assert!(SliderIdentity::from_row_ref(&Row::Separator).is_none());
        assert!(
            SliderIdentity::from_row_ref(&Row::Slider {
                label: "Brightness".into(),
                value: 4,
                min: 1,
                max: 100,
                command: base,
            })
            .is_some()
        );
    }

    #[test]
    fn reset_cancels_drag() {
        let identity = SliderIdentity::from_row("Volume", &command(), 0, 100);
        let mut model = SliderModel::new(identity, 20);
        model.begin_drag(60);
        model.reset();
        assert!(!model.dragging);
        assert_eq!(model.finish_drag(), None);
        assert_eq!(model.display_value(20, 0, 100), 20);
    }
}
