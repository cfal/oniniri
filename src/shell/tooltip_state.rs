//! Per-event-cycle coalescing for tooltip show/hide requests.
//!
//! GPUI dispatches mouse-move listeners in reverse paint order, so a newly
//! hovered control's show request can be followed in the same event by a
//! previously hovered sibling's hide request (or vice versa). Collecting the
//! requests and resolving once per effect cycle makes neighbor transitions
//! order-independent and prefers a concrete tooltip over a stale hide.

/// GPUI can re-deliver a deferred hover=true callback from a redraw after the
/// pointer has left: hit testing during that paint still uses the last inside
/// coordinates. The platform window's own hover state is cleared when
/// Wayland delivers wl_pointer.leave, so reject show requests unless it is
/// true.
pub fn show_request_allowed(window_hovered: bool) -> bool {
    window_hovered
}

/// A delayed show is valid only if its generation was not invalidated by a
/// pointer exit and the bar window still reports hover when the timer fires.
pub fn pending_show_allowed(
    generation: u64,
    pending_generation: u64,
    window_hovered: bool,
) -> bool {
    generation == pending_generation && window_hovered
}

#[derive(Clone, Debug, PartialEq)]
pub struct TooltipRequest {
    pub output: u64,
    pub x: f32,
    pub text: String,
}

/// A hide whose anchor does not match the current pointer is a stale hover
/// callback from a control the pointer already left. On pointer-leave GPUI
/// reports the default pointer position (0), so x=0 must still dismiss.
pub fn hide_is_stale(x: f32, pointer_x: f32) -> bool {
    pointer_x != 0.0 && (x - pointer_x).abs() > 1.0
}

#[derive(Clone, Debug, PartialEq)]
pub enum TooltipResolution {
    Show(TooltipRequest),
    Hide,
    None,
}

#[derive(Default, Debug)]
pub struct TooltipBatch {
    show: Option<TooltipRequest>,
    hide: bool,
    pub scheduled: bool,
}

impl TooltipBatch {
    pub fn request_show(&mut self, request: TooltipRequest) {
        // The last concrete target in the cycle is the active one.
        self.show = Some(request);
    }

    pub fn request_hide(&mut self) {
        self.hide = true;
    }

    pub fn clear_requests(&mut self) {
        self.show = None;
        self.hide = false;
    }

    pub fn resolve(&mut self) -> TooltipResolution {
        self.scheduled = false;
        let show = self.show.take();
        let hide = std::mem::take(&mut self.hide);
        if let Some(request) = show {
            TooltipResolution::Show(request)
        } else if hide {
            TooltipResolution::Hide
        } else {
            TooltipResolution::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(text: &str, x: f32) -> TooltipRequest {
        TooltipRequest {
            output: 1,
            x,
            text: text.to_string(),
        }
    }

    #[test]
    fn show_wins_over_hide_in_both_orders() {
        let mut batch = TooltipBatch::default();
        batch.request_show(request("idle", 1785.0));
        batch.request_hide();
        assert_eq!(
            batch.resolve(),
            TooltipResolution::Show(request("idle", 1785.0))
        );

        let mut batch = TooltipBatch::default();
        batch.request_hide();
        batch.request_show(request("idle", 1785.0));
        assert_eq!(
            batch.resolve(),
            TooltipResolution::Show(request("idle", 1785.0))
        );
    }

    #[test]
    fn hide_only_still_dismisses_and_neighbors_switch_to_newest_target() {
        let mut batch = TooltipBatch::default();
        batch.request_hide();
        assert_eq!(batch.resolve(), TooltipResolution::Hide);

        batch.request_show(request("first", 100.0));
        batch.request_show(request("second", 200.0));
        batch.request_hide();
        assert_eq!(
            batch.resolve(),
            TooltipResolution::Show(request("second", 200.0))
        );
    }

    #[test]
    fn stale_hide_anchor_is_detected_while_current_pointer_hide_is_accepted() {
        assert!(hide_is_stale(0.0, 1785.0));
        assert!(hide_is_stale(100.0, 1785.0));
        assert!(!hide_is_stale(1785.0, 1785.0));
        assert!(!hide_is_stale(1784.5, 1785.0));
        // Pointer leave reports 0,0 in GPUI; never suppress those hides.
        assert!(!hide_is_stale(1785.0, 0.0));
        assert!(!hide_is_stale(0.0, 0.0));

        let mut batch = TooltipBatch::default();
        batch.request_show(request("idle", 1785.0));
        if !hide_is_stale(0.0, 1785.0) {
            batch.request_hide();
        }
        assert_eq!(
            batch.resolve(),
            TooltipResolution::Show(request("idle", 1785.0))
        );
    }

    #[test]
    fn stale_hover_redraw_and_pending_timer_are_rejected_after_leave() {
        // While the pointer is genuinely over the bar, show requests are allowed.
        assert!(show_request_allowed(true));
        assert!(pending_show_allowed(4, 4, true));

        // Wayland Leave: MouseExited dismisses synchronously and bumps the
        // generation, then clears window hover before the next redraw.
        assert!(!pending_show_allowed(5, 4, false));
        assert!(!pending_show_allowed(5, 4, true));

        // A deferred hover=true callback from a redraw after leave must not
        // schedule a new show.
        assert!(!show_request_allowed(false));

        // Even if a stale show slipped through while hover was still true,
        // the delayed open checks window hover and refuses to create a surface.
        assert!(!pending_show_allowed(6, 6, false));

        // A real re-entry (including a right-hand module reached by motion
        // even if GPUI's cached hover listener state stayed true) clears
        // window hover and can show normally again; a stale show dropped above
        // must not clear another display's valid tooltip.
        assert!(show_request_allowed(true));
        let mut batch = TooltipBatch::default();
        batch.request_show(request("clock", 1780.0));
        assert_eq!(
            batch.resolve(),
            TooltipResolution::Show(request("clock", 1780.0))
        );
        assert!(pending_show_allowed(7, 7, true));
    }

    #[test]
    fn clear_requests_leaves_scheduled_flush_clean() {
        let mut batch = TooltipBatch {
            scheduled: true,
            ..Default::default()
        };
        batch.request_show(request("stale", 50.0));
        batch.clear_requests();
        assert_eq!(batch.resolve(), TooltipResolution::None);
        assert!(!batch.scheduled);
        assert_eq!(batch.resolve(), TooltipResolution::None);
    }
}
