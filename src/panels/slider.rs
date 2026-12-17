//! Pure value mapping and state transitions for slider rows.

use std::time::{Duration, Instant};

#[cfg(test)]
use crate::model::Row;
use crate::model::{Command, Service};

/// How long a local slider value may wait for the authoritative state to
/// confirm it before the control reverts to the panel's value.
pub(crate) const CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);

/// Minimum interval between absolute writes emitted while dragging a slider.
pub(crate) const DRAG_WRITE_INTERVAL: Duration = Duration::from_millis(50);

/// Result of advancing or flushing the active drag's write throttle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SliderDragWrite {
    /// Nothing new to write and no trailing write pending.
    None,
    /// Write this absolute value now.
    Send { value: i32 },
    /// Hold the latest drag value until `deadline` unless a later event
    /// resolves it earlier.
    Deferred { deadline: Instant },
}

/// Commit result returned when a drag ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SliderRelease {
    pub value: i32,
    pub deadline: Instant,
    /// False when the committed value was already written during the drag.
    pub dispatch: bool,
}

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
    drag_epoch: u64,
    drag_last_sent: Option<i32>,
    drag_last_sent_at: Option<Instant>,
    drag_trailing_due: Option<Instant>,
    drag_known_values: Vec<i32>,
    pending_stale_echoes: Vec<i32>,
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
            drag_epoch: 0,
            drag_last_sent: None,
            drag_last_sent_at: None,
            drag_trailing_due: None,
            drag_known_values: Vec::new(),
            pending_stale_echoes: Vec::new(),
        }
    }

    fn clear_pending(&mut self) {
        self.pending_value = None;
        self.pending_deadline = None;
        self.pending_stale_echoes.clear();
    }

    fn clear_drag_writes(&mut self) {
        self.drag_last_sent = None;
        self.drag_last_sent_at = None;
        self.drag_trailing_due = None;
        self.drag_known_values.clear();
    }

    fn record_drag_value(&mut self, value: i32) {
        if !self.drag_known_values.contains(&value) {
            self.drag_known_values.push(value);
        }
    }

    pub fn drag_epoch(&self) -> u64 {
        self.drag_epoch
    }

    pub fn trailing_deadline(&self) -> Option<Instant> {
        self.drag_trailing_due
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
        let row_changed = row_value != self.last_row_value;
        if row_changed {
            self.last_row_value = row_value;
        }
        if self.pending_expired_at(now) {
            self.clear_pending();
            return;
        }
        if let Some(pending) = self.pending_value {
            if row_value == pending {
                // An unchanged refresh equal to the pending value must not drop
                // the stale-echo guard while earlier writes are still in flight.
                if row_changed || self.pending_stale_echoes.is_empty() {
                    self.clear_pending();
                }
            } else if row_changed && !self.pending_stale_echoes.contains(&row_value) {
                self.clear_pending();
            }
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

    pub fn begin_drag_at(&mut self, value: i32, now: Instant) -> SliderDragWrite {
        let pending_unconfirmed = self
            .pending_value
            .filter(|pending| *pending != self.last_row_value && !self.pending_expired_at(now));
        let baseline = self.last_row_value;
        let carried_echoes = if pending_unconfirmed.is_some() {
            std::mem::take(&mut self.pending_stale_echoes)
        } else {
            Vec::new()
        };
        let value = clamp_value(value, self.identity.min, self.identity.max);
        self.dragging = true;
        self.drag_epoch = self.drag_epoch.wrapping_add(1);
        self.drag_value = Some(value);
        self.clear_pending();
        self.drag_last_sent = Some(baseline);
        self.drag_last_sent_at = None;
        self.drag_trailing_due = None;
        self.drag_known_values.clear();
        self.record_drag_value(baseline);
        if let Some(pending) = pending_unconfirmed {
            self.record_drag_value(pending);
        }
        for echo in carried_echoes {
            self.record_drag_value(echo);
        }
        if pending_unconfirmed.is_some() || value != baseline {
            self.drag_last_sent = Some(value);
            self.drag_last_sent_at = Some(now);
            self.record_drag_value(value);
            return SliderDragWrite::Send { value };
        }
        SliderDragWrite::None
    }

    #[cfg(test)]
    pub fn begin_drag(&mut self, value: i32) {
        self.begin_drag_at(value, Instant::now());
    }

    pub fn drag_to_at(&mut self, value: i32, now: Instant) -> SliderDragWrite {
        if !self.dragging {
            return SliderDragWrite::None;
        }
        let value = clamp_value(value, self.identity.min, self.identity.max);
        if self.drag_value == Some(value) {
            return match self.drag_trailing_due {
                Some(deadline) => SliderDragWrite::Deferred { deadline },
                None => SliderDragWrite::None,
            };
        }
        self.drag_value = Some(value);
        if self.drag_last_sent == Some(value) {
            self.drag_trailing_due = None;
            return SliderDragWrite::None;
        }
        let can_send_now = match self.drag_last_sent_at {
            None => true,
            Some(sent_at) => now >= sent_at + DRAG_WRITE_INTERVAL,
        };
        if can_send_now {
            self.drag_last_sent = Some(value);
            self.drag_last_sent_at = Some(now);
            self.drag_trailing_due = None;
            self.record_drag_value(value);
            return SliderDragWrite::Send { value };
        }
        let sent_at = self.drag_last_sent_at.unwrap_or(now);
        let deadline = sent_at + DRAG_WRITE_INTERVAL;
        self.drag_trailing_due = Some(deadline);
        SliderDragWrite::Deferred { deadline }
    }

    #[cfg(test)]
    pub fn drag_to(&mut self, value: i32) -> SliderDragWrite {
        self.drag_to_at(value, Instant::now())
    }

    /// Keyboard adjustments are ignored while a pointer drag owns the slider.
    pub fn keyboard_adjustment(&self, current: i32, key: &str, min: i32, max: i32) -> Option<i32> {
        if self.dragging {
            return None;
        }
        keyboard_adjust(current, key, min, max)
    }

    /// Flush the single trailing write scheduled for an active drag once its
    /// deadline has elapsed. Returns `None` if the drag ended or its value no
    /// longer differs from the last written value.
    pub fn flush_trailing_at(&mut self, now: Instant) -> SliderDragWrite {
        if !self.dragging {
            self.drag_trailing_due = None;
            return SliderDragWrite::None;
        }
        let Some(deadline) = self.drag_trailing_due else {
            return SliderDragWrite::None;
        };
        if now < deadline {
            return SliderDragWrite::Deferred { deadline };
        }
        self.drag_trailing_due = None;
        let Some(raw_value) = self.drag_value else {
            return SliderDragWrite::None;
        };
        let value = clamp_value(raw_value, self.identity.min, self.identity.max);
        if self.drag_last_sent == Some(value) {
            return SliderDragWrite::None;
        }
        self.drag_last_sent = Some(value);
        self.drag_last_sent_at = Some(now);
        self.record_drag_value(value);
        SliderDragWrite::Send { value }
    }

    pub fn cancel_drag(&mut self) {
        self.dragging = false;
        self.drag_value = None;
        self.drag_epoch = self.drag_epoch.wrapping_add(1);
        self.clear_drag_writes();
    }

    pub fn finish_drag_at_value(&mut self, value: i32, now: Instant) -> Option<SliderRelease> {
        if !self.dragging {
            return None;
        }
        let value = clamp_value(value, self.identity.min, self.identity.max);
        self.dragging = false;
        self.drag_epoch = self.drag_epoch.wrapping_add(1);
        self.drag_value = None;
        self.drag_trailing_due = None;
        let dispatch = self.drag_last_sent != Some(value);
        if dispatch {
            self.record_drag_value(value);
        }
        let stale_echoes: Vec<i32> = self
            .drag_known_values
            .iter()
            .copied()
            .filter(|known| *known != value)
            .collect();
        self.clear_drag_writes();
        let deadline = now + CONFIRM_TIMEOUT;
        self.pending_value = Some(value);
        self.pending_deadline = Some(deadline);
        self.pending_stale_echoes = stale_echoes;
        Some(SliderRelease {
            value,
            deadline,
            dispatch,
        })
    }

    /// Finish a drag and return the committed value, if a drag was active.
    #[cfg(test)]
    pub fn finish_drag_at(&mut self, now: Instant) -> Option<i32> {
        if !self.dragging {
            return None;
        }
        let value = self.drag_value.unwrap_or(self.last_row_value);
        self.finish_drag_at_value(value, now)
            .map(|release| release.value)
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
        self.pending_stale_echoes.clear();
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
        self.drag_epoch = self.drag_epoch.wrapping_add(1);
        self.clear_drag_writes();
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
            epoch: 7,
            service: Service::Audio,
            verb: "set-volume".into(),
            target: "sink".into(),
            value: 10,
            input: "alsa_output.speaker".into(),
        };
        let next = command_with_value(&base, 42);
        assert_eq!(next.value, 42);
        assert_eq!(next.epoch, 7);
        assert_eq!(next.service, Service::Audio);
        assert_eq!(next.verb, "set-volume");
        assert_eq!(next.target, "sink");
        assert_eq!(next.input, "alsa_output.speaker");
        assert_eq!(base.value, 10);

        let brightness = Command::new(Service::System, "brightness", "set").value(30);
        let next = command_with_value(&brightness, 65);
        assert_eq!(next.service, Service::System);
        assert_eq!(next.verb, "brightness");
        assert_eq!(next.target, "set");
        assert_eq!(next.value, 65);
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

    fn audio_slider(row: i32) -> SliderModel {
        SliderModel::new(SliderIdentity::from_row("Volume", &command(), 0, 100), row)
    }

    fn brightness_slider(row: i32) -> SliderModel {
        SliderModel::new(
            SliderIdentity::from_row(
                "Brightness",
                &Command::new(Service::System, "brightness", "set"),
                1,
                100,
            ),
            row,
        )
    }

    #[test]
    fn drag_writes_are_leading_throttled_and_trailing_flushed() {
        assert!(DRAG_WRITE_INTERVAL >= Duration::from_millis(40));
        assert!(DRAG_WRITE_INTERVAL <= Duration::from_millis(60));
        let t0 = Instant::now();
        let mut model = audio_slider(50);
        assert_eq!(model.trailing_deadline(), None);

        model.begin_drag_at(50, t0);
        // Unchanged integer values are deduplicated, including the baseline.
        assert_eq!(model.drag_to_at(50, t0), SliderDragWrite::None);
        assert_eq!(model.trailing_deadline(), None);

        // The first changed value writes immediately.
        assert_eq!(
            model.drag_to_at(55, t0),
            SliderDragWrite::Send { value: 55 }
        );
        assert_eq!(model.trailing_deadline(), None);

        // Motion within the interval updates the knob and keeps one trailing
        // deadline anchored to the last write.
        let due = t0 + DRAG_WRITE_INTERVAL;
        assert_eq!(
            model.drag_to_at(60, t0 + Duration::from_millis(10)),
            SliderDragWrite::Deferred { deadline: due }
        );
        assert_eq!(model.trailing_deadline(), Some(due));
        assert_eq!(
            model.drag_to_at(70, t0 + Duration::from_millis(30)),
            SliderDragWrite::Deferred { deadline: due }
        );
        assert_eq!(model.trailing_deadline(), Some(due));
        // Repeating the current integer while deferred still targets the same
        // single trailing write.
        assert_eq!(
            model.drag_to_at(70, t0 + Duration::from_millis(40)),
            SliderDragWrite::Deferred { deadline: due }
        );
        assert_eq!(model.display_value(50, 0, 100), 70);

        // Pausing mid-drag flushes the latest value at the bounded deadline.
        assert_eq!(
            model.flush_trailing_at(due),
            SliderDragWrite::Send { value: 70 }
        );
        assert_eq!(model.trailing_deadline(), None);
        // Flushing again or repeating the same integer emits nothing.
        assert_eq!(model.flush_trailing_at(due), SliderDragWrite::None);
        assert_eq!(model.drag_to_at(70, due), SliderDragWrite::None);

        // After the interval the next change is immediate again.
        assert_eq!(
            model.drag_to_at(80, t0 + Duration::from_millis(100)),
            SliderDragWrite::Send { value: 80 }
        );
        // A deferred change released inside the throttle window is still
        // delivered on release using the release value.
        assert_eq!(
            model.drag_to_at(90, t0 + Duration::from_millis(110)),
            SliderDragWrite::Deferred {
                deadline: t0 + Duration::from_millis(150)
            }
        );
        let release_at = t0 + Duration::from_millis(115);
        let release = model
            .finish_drag_at_value(90, release_at)
            .expect("active drag");
        assert_eq!(release.value, 90);
        assert!(release.dispatch);
        assert_eq!(release.deadline, release_at + CONFIRM_TIMEOUT);
        assert_eq!(model.trailing_deadline(), None);
        // Stale trailing wakeups after release do nothing.
        assert_eq!(
            model.flush_trailing_at(t0 + Duration::from_secs(1)),
            SliderDragWrite::None
        );
    }

    #[test]
    fn press_on_new_value_writes_immediately_and_dedupes_motion_and_release() {
        let t0 = Instant::now();
        let mut model = audio_slider(50);
        // Pressing the track at a different value writes before any motion.
        assert_eq!(
            model.begin_drag_at(70, t0),
            SliderDragWrite::Send { value: 70 }
        );
        assert_eq!(model.display_value(50, 0, 100), 70);
        assert_eq!(model.trailing_deadline(), None);
        // Repeated motion events resolving to the same integer do nothing.
        assert_eq!(
            model.drag_to_at(70, t0 + Duration::from_millis(10)),
            SliderDragWrite::None
        );
        assert_eq!(
            model.drag_to_at(70, t0 + Duration::from_millis(20)),
            SliderDragWrite::None
        );
        // Releasing on the already written value deduplicates the release.
        let release = model
            .finish_drag_at_value(70, t0 + Duration::from_millis(30))
            .expect("active drag");
        assert_eq!(release.value, 70);
        assert!(!release.dispatch);
        assert_eq!(model.pending_value, Some(70));
        assert_eq!(model.trailing_deadline(), None);

        // Pressing at the current value emits nothing until the value changes.
        let mut same = audio_slider(50);
        assert_eq!(same.begin_drag_at(50, t0), SliderDragWrite::None);
        assert_eq!(
            same.drag_to_at(50, t0 + Duration::from_millis(10)),
            SliderDragWrite::None
        );
        let release = same
            .finish_drag_at_value(50, t0 + Duration::from_millis(20))
            .expect("active drag");
        assert!(!release.dispatch);
    }

    #[test]
    fn drag_release_delivers_latest_and_dedupes_already_sent_value() {
        let t0 = Instant::now();
        let deferred_due = t0 + DRAG_WRITE_INTERVAL;
        let mut model = audio_slider(20);
        model.begin_drag_at(20, t0);
        assert_eq!(
            model.drag_to_at(40, t0),
            SliderDragWrite::Send { value: 40 }
        );
        // Within the throttle window release commits a different value now.
        assert_eq!(
            model.drag_to_at(45, t0 + Duration::from_millis(10)),
            SliderDragWrite::Deferred {
                deadline: deferred_due
            }
        );
        let release = model
            .finish_drag_at_value(47, t0 + Duration::from_millis(20))
            .expect("active drag");
        assert_eq!(release.value, 47);
        assert!(release.dispatch);
        assert_eq!(model.display_value(20, 0, 100), 47);
        assert_eq!(model.pending_value, Some(47));

        // Releasing at the already written value does not duplicate it.
        let mut same = audio_slider(20);
        same.begin_drag_at(20, t0);
        assert_eq!(same.drag_to_at(40, t0), SliderDragWrite::Send { value: 40 });
        assert_eq!(
            same.drag_to_at(45, t0 + Duration::from_millis(10)),
            SliderDragWrite::Deferred {
                deadline: deferred_due
            }
        );
        let release = same
            .finish_drag_at_value(40, t0 + Duration::from_millis(20))
            .expect("active drag");
        assert_eq!(release.value, 40);
        assert!(!release.dispatch);
        assert_eq!(same.pending_value, Some(40));
        assert_eq!(same.trailing_deadline(), None);

        // A drag with no value change writes nothing on release either.
        let mut unchanged = audio_slider(50);
        unchanged.begin_drag_at(50, t0);
        assert_eq!(
            unchanged.drag_to_at(50, t0 + Duration::from_millis(10)),
            SliderDragWrite::None
        );
        let release = unchanged
            .finish_drag_at_value(50, t0 + Duration::from_millis(20))
            .expect("active drag");
        assert_eq!(release.value, 50);
        assert!(!release.dispatch);
        assert_eq!(unchanged.trailing_deadline(), None);
    }

    #[test]
    fn intermediate_echoes_do_not_move_thumb_backwards_after_release() {
        let t0 = Instant::now();
        let mut model = audio_slider(20);
        model.begin_drag_at(20, t0);
        assert_eq!(
            model.drag_to_at(40, t0),
            SliderDragWrite::Send { value: 40 }
        );
        assert_eq!(
            model.drag_to_at(60, t0 + Duration::from_millis(10)),
            SliderDragWrite::Deferred {
                deadline: t0 + DRAG_WRITE_INTERVAL
            }
        );
        assert_eq!(
            model.flush_trailing_at(t0 + DRAG_WRITE_INTERVAL),
            SliderDragWrite::Send { value: 60 }
        );
        let release = model
            .finish_drag_at_value(80, t0 + Duration::from_millis(60))
            .expect("active drag");
        assert!(release.dispatch);
        assert_eq!(model.display_value(20, 0, 100), 80);

        // Intermediate echoes from this drag arrive after release. They update
        // the authoritative baseline for a later timeout but must not pull the
        // knob backwards away from the committed value.
        for (offset, echo) in [(70, 40), (80, 60), (90, 20)] {
            let now = t0 + Duration::from_millis(offset);
            model.sync_value_at(echo, now);
            assert_eq!(model.last_row_value, echo);
            assert_eq!(model.pending_value, Some(80));
            assert_eq!(model.display_value_at(echo, 0, 100, now), 80);
        }
        // The final authoritative value confirms and clears pending state.
        let confirmed_at = t0 + Duration::from_millis(100);
        model.sync_value_at(80, confirmed_at);
        assert_eq!(model.pending_value, None);
        assert_eq!(model.pending_stale_echoes, Vec::<i32>::new());
        assert_eq!(model.display_value_at(80, 0, 100, confirmed_at), 80);

        // Releasing back to the current value after writing an intermediate
        // still guards against that intermediate echo after release, even if an
        // unchanged refresh reports the final value first.
        let mut back = audio_slider(50);
        back.begin_drag_at(50, t0);
        assert_eq!(back.drag_to_at(40, t0), SliderDragWrite::Send { value: 40 });
        let release = back
            .finish_drag_at_value(50, t0 + Duration::from_millis(10))
            .expect("active drag");
        assert!(release.dispatch);
        back.sync_value_at(50, t0 + Duration::from_millis(20));
        assert_eq!(back.pending_value, Some(50));
        back.sync_value_at(40, t0 + Duration::from_millis(30));
        assert_eq!(back.pending_value, Some(50));
        assert_eq!(
            back.display_value_at(40, 0, 100, t0 + Duration::from_millis(30)),
            50
        );
        back.sync_value_at(50, t0 + Duration::from_millis(40));
        assert_eq!(back.pending_value, None);
        assert_eq!(
            back.display_value_at(50, 0, 100, t0 + Duration::from_millis(40)),
            50
        );

        // Stale echoes cannot keep a pending value alive past its timeout.
        let mut expired = audio_slider(20);
        expired.begin_drag_at(20, t0);
        assert_eq!(
            expired.drag_to_at(40, t0),
            SliderDragWrite::Send { value: 40 }
        );
        let release_at = t0 + Duration::from_millis(10);
        expired.finish_drag_at_value(80, release_at);
        expired.sync_value_at(40, t0 + Duration::from_millis(20));
        assert_eq!(
            expired.display_value_at(40, 0, 100, t0 + Duration::from_millis(20)),
            80
        );
        let deadline = release_at + CONFIRM_TIMEOUT;
        assert_eq!(expired.display_value_at(40, 0, 100, deadline), 40);
        assert!(expired.expire_pending_at(deadline));

        // Keyboard pending values still yield immediately to an unrelated
        // authoritative change.
        let mut keyboard = audio_slider(20);
        keyboard.set_pending_at(90, t0);
        keyboard.sync_value_at(40, t0 + Duration::from_millis(10));
        assert_eq!(keyboard.pending_value, None);
        assert_eq!(keyboard.display_value(40, 0, 100), 40);
    }

    #[test]
    fn passive_updates_and_cancels_never_emit_drag_writes() {
        let t0 = Instant::now();
        let mut model = audio_slider(50);
        // Passive updates only reflect the authoritative value.
        model.sync_value_at(65, t0);
        assert_eq!(model.last_row_value, 65);
        assert_eq!(model.display_value(65, 0, 100), 65);
        assert!(!model.dragging);
        assert_eq!(model.trailing_deadline(), None);
        assert_eq!(model.pending_value, None);

        assert_eq!(model.begin_drag_at(65, t0), SliderDragWrite::None);
        assert_eq!(
            model.drag_to_at(40, t0),
            SliderDragWrite::Send { value: 40 }
        );
        assert_eq!(
            model.drag_to_at(30, t0 + Duration::from_millis(10)),
            SliderDragWrite::Deferred {
                deadline: t0 + DRAG_WRITE_INTERVAL
            }
        );
        let epoch = model.drag_epoch();
        model.cancel_drag();
        assert!(!model.dragging);
        assert_ne!(model.drag_epoch(), epoch);
        assert_eq!(model.trailing_deadline(), None);
        assert_eq!(model.pending_value, None);
        // A timer from the cancelled drag cannot flush the discarded value.
        assert_eq!(
            model.flush_trailing_at(t0 + Duration::from_secs(1)),
            SliderDragWrite::None
        );
        assert_eq!(model.display_value(65, 0, 100), 65);

        // A new drag gets a fresh epoch and a press on a new value writes
        // immediately without waiting for motion.
        let later = t0 + Duration::from_secs(2);
        assert_eq!(
            model.begin_drag_at(50, later),
            SliderDragWrite::Send { value: 50 }
        );
        assert_ne!(model.drag_epoch(), epoch);
        assert_eq!(
            model.drag_to_at(40, later + Duration::from_millis(10)),
            SliderDragWrite::Deferred {
                deadline: later + DRAG_WRITE_INTERVAL
            }
        );
        let release = model
            .finish_drag_at_value(40, later + Duration::from_millis(20))
            .expect("active drag");
        assert!(release.dispatch);
        assert_eq!(model.trailing_deadline(), None);
        assert_eq!(model.display_value(65, 0, 100), 40);

        // Hiding/resetting the panel cancels both pending confirmation and any
        // remaining drag write state without touching the authoritative value.
        let released_epoch = model.drag_epoch();
        model.reset();
        assert_ne!(model.drag_epoch(), released_epoch);
        assert_eq!(model.pending_value, None);
        assert_eq!(model.display_value(65, 0, 100), 65);
        assert_eq!(
            model.flush_trailing_at(later + Duration::from_secs(1)),
            SliderDragWrite::None
        );
    }

    #[test]
    fn new_gesture_retries_unconfirmed_target_and_can_reverse_it() {
        let t0 = Instant::now();
        let mut model = audio_slider(50);
        // The first gesture writes 70, but the write never confirms: the
        // authoritative value stays 50 while optimistic 70 remains displayed.
        assert_eq!(model.begin_drag_at(50, t0), SliderDragWrite::None);
        assert_eq!(
            model.drag_to_at(70, t0),
            SliderDragWrite::Send { value: 70 }
        );
        let release = model
            .finish_drag_at_value(70, t0 + Duration::from_millis(10))
            .expect("active drag");
        assert!(!release.dispatch);
        assert_eq!(model.pending_value, Some(70));
        let failed_at = t0 + Duration::from_millis(20);
        assert_eq!(model.display_value_at(50, 0, 100, failed_at), 70);
        model.sync_value_at(50, failed_at);
        assert_eq!(model.pending_value, Some(70));

        // Clicking the optimistic same position (70) must retry the absolute
        // write instead of deduping against the unconfirmed pending value.
        let retry_at = t0 + Duration::from_millis(30);
        assert_eq!(
            model.begin_drag_at(70, retry_at),
            SliderDragWrite::Send { value: 70 }
        );
        assert_eq!(
            model.drag_to_at(70, retry_at + Duration::from_millis(5)),
            SliderDragWrite::None
        );
        let retry_release = model
            .finish_drag_at_value(70, retry_at + Duration::from_millis(10))
            .expect("active drag");
        assert!(!retry_release.dispatch);
        assert_eq!(model.pending_value, Some(70));
        assert_eq!(
            model.display_value_at(50, 0, 100, retry_at + Duration::from_millis(15)),
            70
        );

        // A new gesture at the authoritative 50 can still reverse the
        // outstanding 70 write; release dedupes the already-sent reversal.
        let reverse_at = t0 + Duration::from_millis(60);
        assert_eq!(
            model.begin_drag_at(50, reverse_at),
            SliderDragWrite::Send { value: 50 }
        );
        let reverse_release = model
            .finish_drag_at_value(50, reverse_at + Duration::from_millis(10))
            .expect("active drag");
        assert!(!reverse_release.dispatch);
        assert_eq!(model.pending_value, Some(50));

        // A late echo of the reversed 70 must not pull the thumb backwards.
        let stale_echo_at = reverse_at + Duration::from_millis(20);
        model.sync_value_at(70, stale_echo_at);
        assert_eq!(model.pending_value, Some(50));
        assert_eq!(model.display_value_at(70, 0, 100, stale_echo_at), 50);
        let confirm_at = reverse_at + Duration::from_millis(30);
        model.sync_value_at(50, confirm_at);
        assert_eq!(model.pending_value, None);
        assert_eq!(model.display_value_at(50, 0, 100, confirm_at), 50);
    }

    #[test]
    fn pointer_drag_ignores_keyboard_adjustments() {
        let t0 = Instant::now();
        let mut model = audio_slider(50);
        assert_eq!(model.begin_drag_at(50, t0), SliderDragWrite::None);
        assert_eq!(
            model.drag_to_at(40, t0),
            SliderDragWrite::Send { value: 40 }
        );
        // End during an active pointer drag must not jump to 100 or leave
        // pending state that conflicts with the pointer value.
        assert_eq!(model.keyboard_adjustment(40, "end", 0, 100), None);
        assert_eq!(model.pending_value, None);
        assert_eq!(model.display_value_at(50, 0, 100, t0), 40);
        let release_at = t0 + Duration::from_millis(10);
        let release = model
            .finish_drag_at_value(40, release_at)
            .expect("active drag");
        assert!(!release.dispatch);
        assert_eq!(model.pending_value, Some(40));
        assert_eq!(
            model.display_value_at(50, 0, 100, release_at + Duration::from_millis(5)),
            40
        );

        // After release keyboard adjustment resumes normally.
        assert_eq!(model.keyboard_adjustment(40, "end", 0, 100), Some(100));
        model.set_pending_at(100, release_at + Duration::from_millis(10));
        assert_eq!(
            model.display_value_at(40, 0, 100, release_at + Duration::from_millis(15)),
            100
        );
    }

    #[test]
    fn raw_zero_brightness_clamps_display_and_clicking_minimum_writes_one_once() {
        let t0 = Instant::now();
        let mut model = brightness_slider(0);
        assert_eq!(model.display_value_at(0, 1, 100, t0), 1);

        // Passive raw zero updates clamp for display and emit no write.
        let passive_at = t0 + Duration::from_millis(10);
        model.sync_value_at(0, passive_at);
        assert_eq!(model.last_row_value, 0);
        assert_eq!(model.display_value_at(0, 1, 100, passive_at), 1);
        assert!(!model.dragging);
        assert_eq!(model.trailing_deadline(), None);
        assert_eq!(model.pending_value, None);

        // Clicking at the clamped minimum compares against raw 0 and sends
        // absolute 1 once; motion and release dedupe the same value.
        let click_at = t0 + Duration::from_millis(20);
        assert_eq!(
            model.begin_drag_at(1, click_at),
            SliderDragWrite::Send { value: 1 }
        );
        assert_eq!(
            model.drag_to_at(1, click_at + Duration::from_millis(5)),
            SliderDragWrite::None
        );
        let release = model
            .finish_drag_at_value(1, click_at + Duration::from_millis(10))
            .expect("active drag");
        assert_eq!(release.value, 1);
        assert!(!release.dispatch);
        assert_eq!(model.trailing_deadline(), None);
        assert_eq!(model.pending_value, Some(1));
        assert_eq!(
            model.display_value_at(0, 1, 100, click_at + Duration::from_millis(15)),
            1
        );

        // Confirmation clears pending; a later passive raw zero still clamps
        // the display without producing a write.
        let confirmed_at = click_at + Duration::from_millis(20);
        model.sync_value_at(1, confirmed_at);
        assert_eq!(model.pending_value, None);
        assert_eq!(model.display_value_at(1, 1, 100, confirmed_at), 1);
        let passive_again = confirmed_at + Duration::from_millis(5);
        model.sync_value_at(0, passive_again);
        assert_eq!(model.last_row_value, 0);
        assert_eq!(model.display_value_at(0, 1, 100, passive_again), 1);
        assert!(!model.dragging);
        assert_eq!(model.trailing_deadline(), None);
        assert_eq!(model.pending_value, None);
    }
}
