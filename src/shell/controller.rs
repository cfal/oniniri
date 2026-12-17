//! Pure popup-controller state machine: one open popup, toggle semantics,
//! generation tracking and the bounded blur-race fallback.

use crate::model::Panel;
use crate::shell::layout::is_window_menu;
use std::fmt;
use std::time::{Duration, Instant};

pub const BLUR_SUPPRESS_WINDOW: Duration = Duration::from_millis(200);

#[derive(Clone, PartialEq, Eq)]
pub enum ContentState {
    Loading,
    Loaded(Panel),
}

impl fmt::Debug for ContentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loading => f.write_str("Loading"),
            Self::Loaded(panel) => f.debug_tuple("Loaded").field(&panel.title).finish(),
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct PopupSession {
    pub output: u64,
    pub key: String,
    pub anchor_x: f32,
    pub content: ContentState,
    pub generation: u64,
}

impl fmt::Debug for PopupSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PopupSession")
            .field("output", &self.output)
            .field("key", &self.key)
            .field("anchor_x", &self.anchor_x)
            .field("content", &self.content)
            .field("generation", &self.generation)
            .finish()
    }
}

impl PopupSession {
    pub fn is_loading(&self) -> bool {
        matches!(self.content, ContentState::Loading)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerKind {
    Panel,
    Open,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TriggerOutcome {
    /// A blur-raced duplicate or an Open while the same menu is still loading. No command or window change.
    Suppressed,
    Closed {
        previous: PopupSession,
    },
    Shown {
        session: PopupSession,
        send_command: bool,
        reuse_window: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum SyncOutcome {
    Unchanged,
    Updated { session: PopupSession },
    Closed { previous: PopupSession },
}

#[derive(Clone, Debug)]
struct Suppression {
    output: u64,
    key: String,
    at: Instant,
}

#[derive(Clone, Debug, Default)]
pub struct PopupController {
    current: Option<PopupSession>,
    generation: u64,
    suppression: Option<Suppression>,
}

impl PopupController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current(&self) -> Option<&PopupSession> {
        self.current.as_ref()
    }

    #[cfg(test)]
    pub fn visible_key(&self) -> Option<&str> {
        self.current.as_ref().map(|session| session.key.as_str())
    }

    pub fn is_window_menu_open(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|session| is_window_menu(&session.key))
    }

    fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    pub fn trigger(
        &mut self,
        kind: TriggerKind,
        output: u64,
        key: String,
        anchor_x: f32,
        now: Instant,
        resolved: Option<Panel>,
    ) -> TriggerOutcome {
        self.trigger_inner(kind, output, key, anchor_x, now, resolved, true)
    }

    /// Programmatic activation (for example `oniniri ctl panel`) is never
    /// absorbed by the pointer blur-race suppression.
    pub fn trigger_programmatic(
        &mut self,
        output: u64,
        key: String,
        anchor_x: f32,
        now: Instant,
        resolved: Option<Panel>,
    ) -> TriggerOutcome {
        self.trigger_inner(
            TriggerKind::Panel,
            output,
            key,
            anchor_x,
            now,
            resolved,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn trigger_inner(
        &mut self,
        kind: TriggerKind,
        output: u64,
        key: String,
        anchor_x: f32,
        now: Instant,
        resolved: Option<Panel>,
        check_suppression: bool,
    ) -> TriggerOutcome {
        let is_open = kind == TriggerKind::Open;

        if let Some(current) = &self.current {
            if current.output == output && current.key == key {
                if is_open && current.is_loading() {
                    // The menu is already being loaded; never activate it twice.
                    return TriggerOutcome::Suppressed;
                }
                let previous = self.current.take().expect("checked above");
                self.suppression = None;
                return TriggerOutcome::Closed { previous };
            }

            let reuse_window =
                current.output == output && (current.anchor_x - anchor_x).abs() < 0.01;
            let previous_open = is_open;
            let generation = self.next_generation();
            let content = match resolved {
                Some(panel) => ContentState::Loaded(panel),
                None => ContentState::Loading,
            };
            let session = PopupSession {
                output,
                key,
                anchor_x,
                content,
                generation,
            };
            self.current = Some(session.clone());
            self.suppression = None;
            return TriggerOutcome::Shown {
                session,
                send_command: previous_open,
                reuse_window,
            };
        }

        if check_suppression {
            if let Some(suppression) = self.suppression.take() {
                let fresh = now.saturating_duration_since(suppression.at) <= BLUR_SUPPRESS_WINDOW;
                if fresh && suppression.output == output && suppression.key == key {
                    return TriggerOutcome::Suppressed;
                }
            }
        } else {
            self.suppression = None;
        }

        let generation = self.next_generation();
        let content = match resolved {
            Some(panel) => ContentState::Loaded(panel),
            None => ContentState::Loading,
        };
        let session = PopupSession {
            output,
            key,
            anchor_x,
            content,
            generation,
        };
        self.current = Some(session.clone());
        TriggerOutcome::Shown {
            session,
            send_command: is_open,
            reuse_window: false,
        }
    }

    /// Dismiss because the popup lost keyboard focus. Records a single-shot
    /// suppression for the same trigger on the same output.
    pub fn dismiss_by_blur(&mut self, now: Instant) -> Option<PopupSession> {
        let current = self.current.take()?;
        self.suppression = Some(Suppression {
            output: current.output,
            key: current.key.clone(),
            at: now,
        });
        Some(current)
    }

    /// Explicit dismissal (Escape, Close, output removal, window closed).
    pub fn dismiss(&mut self) -> Option<PopupSession> {
        self.suppression = None;
        self.current.take()
    }

    pub fn dismiss_output(&mut self, output: u64) -> Option<PopupSession> {
        if self
            .suppression
            .as_ref()
            .is_some_and(|suppression| suppression.output == output)
        {
            self.suppression = None;
        }
        if self
            .current
            .as_ref()
            .is_some_and(|current| current.output == output)
        {
            self.suppression = None;
            self.current.take()
        } else {
            None
        }
    }

    /// Reconcile the open popup with a new snapshot. Async panel content may
    /// arrive later; a loaded panel disappearing closes the popup without
    /// reopening it.
    pub fn sync_snapshot(&mut self, resolve: impl Fn(&str) -> Option<Panel>) -> SyncOutcome {
        let Some(current) = self.current.as_mut() else {
            return SyncOutcome::Unchanged;
        };
        match &current.content {
            ContentState::Loading => match resolve(&current.key) {
                Some(panel) => {
                    current.content = ContentState::Loaded(panel);
                    SyncOutcome::Updated {
                        session: current.clone(),
                    }
                }
                None => SyncOutcome::Unchanged,
            },
            ContentState::Loaded(old) => match resolve(&current.key) {
                Some(panel) if panel != *old => {
                    current.content = ContentState::Loaded(panel);
                    SyncOutcome::Updated {
                        session: current.clone(),
                    }
                }
                Some(_) => SyncOutcome::Unchanged,
                None => {
                    let previous = self.current.take().expect("current exists");
                    SyncOutcome::Closed { previous }
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TriggerOutcome::{Closed, Shown};
    use super::*;
    use crate::model::Row;
    use std::time::Duration;

    fn panel(title: &str) -> Panel {
        Panel {
            title: title.to_string(),
            radio: None,
            rows: vec![Row::Text(title.to_string())],
        }
    }

    fn panel_trigger(
        controller: &mut PopupController,
        output: u64,
        key: &str,
        anchor: f32,
        now: Instant,
        resolved: Option<Panel>,
    ) -> TriggerOutcome {
        controller.trigger(
            TriggerKind::Panel,
            output,
            key.to_string(),
            anchor,
            now,
            resolved,
        )
    }

    fn open_trigger(
        controller: &mut PopupController,
        output: u64,
        key: &str,
        anchor: f32,
        now: Instant,
        resolved: Option<Panel>,
    ) -> TriggerOutcome {
        controller.trigger(
            TriggerKind::Open,
            output,
            key.to_string(),
            anchor,
            now,
            resolved,
        )
    }

    #[test]
    fn same_trigger_toggles_closed_and_different_key_switches() {
        let now = Instant::now();
        let mut controller = PopupController::new();
        let Shown {
            session,
            send_command,
            reuse_window,
        } = panel_trigger(
            &mut controller,
            1,
            "audio",
            100.0,
            now,
            Some(panel("Audio")),
        )
        else {
            panic!("expected shown");
        };
        assert!(!send_command);
        assert!(!reuse_window);
        assert_eq!(session.generation, 1);
        assert_eq!(controller.visible_key(), Some("audio"));

        let Closed { previous } = panel_trigger(&mut controller, 1, "audio", 100.0, now, None)
        else {
            panic!("expected closed");
        };
        assert_eq!(previous.key, "audio");
        assert_eq!(controller.visible_key(), None);

        let Shown { session: s1, .. } = panel_trigger(
            &mut controller,
            1,
            "audio",
            100.0,
            now,
            Some(panel("Audio")),
        ) else {
            panic!("expected shown");
        };
        let Shown {
            session: s2,
            reuse_window,
            ..
        } = panel_trigger(&mut controller, 1, "main", 300.0, now, Some(panel("Main")))
        else {
            panic!("expected switched");
        };
        assert!(s2.generation > s1.generation);
        assert_eq!(s2.key, "main");
        assert!(!reuse_window);
        assert_eq!(controller.visible_key(), Some("main"));
    }

    #[test]
    fn same_output_and_anchor_reuses_popup_window() {
        let now = Instant::now();
        let mut controller = PopupController::new();
        let _ = panel_trigger(&mut controller, 1, "main", 500.0, now, Some(panel("Main")));
        let Shown {
            reuse_window,
            session,
            send_command,
        } = panel_trigger(&mut controller, 1, "wifi", 500.0, now, Some(panel("WiFi")))
        else {
            panic!("expected shown");
        };
        assert!(reuse_window);
        assert!(!send_command);
        assert_eq!(session.key, "wifi");
    }

    #[test]
    fn blur_before_click_suppresses_release_once_then_fast_reopen_works() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();
        let _ = panel_trigger(&mut controller, 1, "audio", 100.0, t0, Some(panel("Audio")));

        // Focus loss arrives when pressing the same module; release follows immediately.
        let dismissed = controller.dismiss_by_blur(t0 + Duration::from_millis(10));
        assert!(dismissed.is_some());
        assert_eq!(controller.visible_key(), None);

        let outcome = panel_trigger(
            &mut controller,
            1,
            "audio",
            100.0,
            t0 + Duration::from_millis(30),
            Some(panel("Audio")),
        );
        assert_eq!(outcome, TriggerOutcome::Suppressed);
        assert_eq!(controller.visible_key(), None);

        // A deliberate fast reopen after the release is not swallowed.
        let outcome = panel_trigger(
            &mut controller,
            1,
            "audio",
            100.0,
            t0 + Duration::from_millis(60),
            Some(panel("Audio")),
        );
        assert!(matches!(outcome, TriggerOutcome::Shown { .. }));
        assert_eq!(controller.visible_key(), Some("audio"));
    }

    #[test]
    fn suppression_is_only_for_same_output_and_trigger() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();
        let _ = panel_trigger(&mut controller, 1, "audio", 100.0, t0, Some(panel("Audio")));
        let _ = controller.dismiss_by_blur(t0 + Duration::from_millis(5));

        let other_key = panel_trigger(
            &mut controller,
            1,
            "main",
            200.0,
            t0 + Duration::from_millis(10),
            Some(panel("Main")),
        );
        assert!(matches!(other_key, TriggerOutcome::Shown { .. }));

        let _ = controller.dismiss_by_blur(t0 + Duration::from_millis(20));
        let other_output = panel_trigger(
            &mut controller,
            2,
            "main",
            200.0,
            t0 + Duration::from_millis(25),
            Some(panel("Main")),
        );
        assert!(matches!(other_output, TriggerOutcome::Shown { .. }));
    }

    #[test]
    fn suppression_expires_after_bounded_window() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();
        let _ = panel_trigger(&mut controller, 1, "audio", 100.0, t0, Some(panel("Audio")));
        let _ = controller.dismiss_by_blur(t0);
        let outcome = panel_trigger(
            &mut controller,
            1,
            "audio",
            100.0,
            t0 + BLUR_SUPPRESS_WINDOW + Duration::from_millis(1),
            Some(panel("Audio")),
        );
        assert!(matches!(outcome, TriggerOutcome::Shown { .. }));
    }

    #[test]
    fn click_before_blur_closes_and_late_blur_does_not_suppress_fast_reopen() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();
        let _ = panel_trigger(&mut controller, 1, "audio", 100.0, t0, Some(panel("Audio")));

        // Trigger click is delivered first and toggles the popup closed.
        let outcome = panel_trigger(
            &mut controller,
            1,
            "audio",
            100.0,
            t0 + Duration::from_millis(5),
            None,
        );
        assert!(matches!(outcome, TriggerOutcome::Closed { .. }));
        // Delayed activation false from the closing window finds nothing to dismiss.
        assert!(
            controller
                .dismiss_by_blur(t0 + Duration::from_millis(10))
                .is_none()
        );

        let reopened = panel_trigger(
            &mut controller,
            1,
            "audio",
            100.0,
            t0 + Duration::from_millis(20),
            Some(panel("Audio")),
        );
        assert!(matches!(reopened, TriggerOutcome::Shown { .. }));
    }

    #[test]
    fn open_sends_command_once_when_actually_opened_and_never_on_close_or_duplicate() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();

        let Shown {
            session,
            send_command,
            ..
        } = open_trigger(&mut controller, 1, "tray-7", 300.0, t0, None)
        else {
            panic!("expected shown");
        };
        assert!(send_command);
        assert!(session.is_loading());
        assert_eq!(session.content, ContentState::Loading);

        // Duplicate Open while loading must not activate again.
        assert_eq!(
            open_trigger(
                &mut controller,
                1,
                "tray-7",
                300.0,
                t0 + Duration::from_millis(5),
                None
            ),
            TriggerOutcome::Suppressed
        );

        // Async content arrives.
        let updated = controller.sync_snapshot(|key| (key == "tray-7").then(|| panel("Tray menu")));
        let SyncOutcome::Updated { session } = updated else {
            panic!("expected update");
        };
        assert!(!session.is_loading());

        // Closing the same trigger is a close, never a re-activation.
        let Closed { previous } = open_trigger(
            &mut controller,
            1,
            "tray-7",
            300.0,
            t0 + Duration::from_millis(30),
            None,
        ) else {
            panic!("expected closed");
        };
        assert_eq!(previous.key, "tray-7");
        assert_eq!(controller.visible_key(), None);
    }

    #[test]
    fn tray_submenu_open_switches_to_loading_and_ignores_stale_state() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();
        let _ = open_trigger(
            &mut controller,
            1,
            "tray-root",
            300.0,
            t0,
            Some(panel("Root")),
        );

        let Shown {
            session,
            send_command,
            reuse_window,
        } = open_trigger(
            &mut controller,
            1,
            "tray-sub",
            300.0,
            t0 + Duration::from_millis(10),
            None,
        )
        else {
            panic!("expected shown");
        };
        assert!(send_command);
        assert!(reuse_window);
        assert_eq!(session.key, "tray-sub");
        assert!(session.is_loading());

        // A stale state for the old menu does not change the new menu.
        let stale = controller.sync_snapshot(|key| (key == "tray-root").then(|| panel("Old root")));
        assert_eq!(stale, SyncOutcome::Unchanged);
        assert_eq!(controller.visible_key(), Some("tray-sub"));

        let arrived = controller.sync_snapshot(|key| (key == "tray-sub").then(|| panel("Submenu")));
        assert!(matches!(arrived, SyncOutcome::Updated { session } if !session.is_loading()));
    }

    #[test]
    fn loaded_panel_disappearing_closes_without_reopening() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();
        let _ = open_trigger(&mut controller, 1, "tray-1", 300.0, t0, Some(panel("Menu")));
        let closed = controller.sync_snapshot(|_| None);
        assert!(matches!(closed, SyncOutcome::Closed { previous } if previous.key == "tray-1"));
        assert_eq!(controller.visible_key(), None);
        assert_eq!(
            controller.sync_snapshot(|_| Some(panel("Menu"))),
            SyncOutcome::Unchanged
        );
    }

    #[test]
    fn loading_then_panel_change_syncs_only_when_content_changes() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();
        let _ = panel_trigger(&mut controller, 1, "audio", 100.0, t0, None);
        assert_eq!(controller.sync_snapshot(|_| None), SyncOutcome::Unchanged);
        assert!(matches!(
            controller.sync_snapshot(|_| Some(panel("Audio"))),
            SyncOutcome::Updated { .. }
        ));
        assert_eq!(
            controller.sync_snapshot(|_| Some(panel("Audio"))),
            SyncOutcome::Unchanged
        );
        assert!(matches!(
            controller.sync_snapshot(|_| Some(panel("Audio v2"))),
            SyncOutcome::Updated { .. }
        ));
    }

    #[test]
    fn output_removal_dismisses_popup_and_suppression_for_that_output() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();
        let _ = panel_trigger(&mut controller, 1, "audio", 100.0, t0, Some(panel("Audio")));
        assert_eq!(controller.dismiss_output(2), None);
        assert_eq!(controller.visible_key(), Some("audio"));
        let closed = controller.dismiss_output(1);
        assert!(matches!(closed, Some(session) if session.key == "audio"));
        assert_eq!(controller.visible_key(), None);
        assert!(!controller.is_window_menu_open());
    }

    #[test]
    fn programmatic_panel_is_not_absorbed_by_pointer_blur_suppression() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();
        let _ = panel_trigger(&mut controller, 1, "main", 100.0, t0, Some(panel("Main")));
        let _ = controller.dismiss_by_blur(t0 + Duration::from_millis(5));
        let outcome = controller.trigger_programmatic(
            1,
            "main".to_string(),
            100.0,
            t0 + Duration::from_millis(10),
            Some(panel("Main")),
        );
        assert!(matches!(outcome, TriggerOutcome::Shown { .. }));
        assert_eq!(controller.visible_key(), Some("main"));
    }

    #[test]
    fn window_menu_flags() {
        let t0 = Instant::now();
        let mut controller = PopupController::new();
        let _ = open_trigger(&mut controller, 1, "window-42", 100.0, t0, None);
        assert!(controller.is_window_menu_open());
        let _ = controller.dismiss();
        let _ = open_trigger(&mut controller, 1, "tray-9", 100.0, t0, None);
        assert!(!controller.is_window_menu_open());
    }
}
