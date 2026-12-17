//! Event-stream state for Niri. Applying events never panics on stale IDs.

use super::ipc::SocketIdentity;
use super::plan::{self, LayoutSnap, Outputs, Windows, Workspaces};
use niri_ipc::{Cast, CastTarget, Event, Workspace};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientResize {
    pub id: u64,
    pub before: i32,
    pub after: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UndoKind {
    Split,
    // A fixed-width split needs the original client geometry. Output
    // proportions account for gaps and cannot reconstruct that geometry.
    SplitRight { client_widths: [ClientResize; 2] },
    Move,
}

impl UndoKind {
    pub fn label(self) -> &'static str {
        match self {
            UndoKind::Split | UndoKind::SplitRight { .. } => "Undo split",
            UndoKind::Move => "Undo move",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UndoRecord {
    pub kind: UndoKind,
    pub before: LayoutSnap,
    pub after: LayoutSnap,
    pub affected_ids: Vec<u64>,
    pub moved_members: Vec<u64>,
    pub moved_original_index: Option<usize>,
}

/// A viewport hint, independent of whether the split can safely be undone.
#[derive(Clone, Copy)]
pub struct SplitPair {
    pub workspace: u64,
    pub ids: [u64; 2],
    pub widths: [f64; 2],
}

#[derive(Default)]
pub struct NiriState {
    pub bar_height: u32,
    pub resize_steps: [Option<ResizeSteps>; 2],
    pub workspaces: Workspaces,
    pub windows: Windows,
    pub casts: BTreeMap<u64, Cast>,
    pub overview_open: bool,
    pub config_failed: bool,
    pub outputs: Outputs,
    pub got_workspaces: bool,
    pub got_windows: bool,
    pub outputs_loaded: bool,
    pub last_ordinary_ws: HashMap<String, u64>,
    pub connection_error: Option<String>,
    pub undo: Option<UndoRecord>,
    pub split_pair: Option<SplitPair>,
    pub last_screenshot: Option<String>,
    pub epoch: u64,
    pub connected: bool,
    pub socket_identity: Option<SocketIdentity>,
    pub focus_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TileDimension {
    pub available: f64,
    pub tile: f64,
    pub client: i32,
}

impl TileDimension {
    pub fn percent(self) -> i32 {
        (100.0 * self.tile / self.available).round() as i32
    }
}

/// One short run per axis for the open window menu. Percentages on screen
/// always come from Niri, even when several requests await a client commit.
pub struct ResizeSteps {
    pub id: u64,
    pub epoch: u64,
    pub observed: TileDimension,
    pub targets: std::collections::VecDeque<i32>,
    pub last_step: std::time::Instant,
}

impl ResizeSteps {
    pub fn reconcile(&mut self, id: u64, epoch: u64, axis: TileDimension) -> bool {
        if self.id != id
            || self.epoch != epoch
            || self.observed.available != axis.available
            || self.last_step.elapsed() >= std::time::Duration::from_millis(500)
        {
            return false;
        }
        if self.observed != axis {
            // A client may commit just an intermediate size or skip straight to
            // the last one. A different size supersedes the whole pending run.
            let Some(index) = self.targets.iter().position(|&v| v == axis.percent()) else {
                return false;
            };
            self.targets.drain(..=index);
            self.observed = axis;
        }
        true
    }
}

impl NiriState {
    /// Tile dimensions are logical pixels. Exclude the space reserved by our
    /// bar so an ordinary full-height column reads 100% at any output scale.
    pub fn tile_dimensions(&self, window: &niri_ipc::Window) -> Option<[TileDimension; 2]> {
        plan::tiled_pos(window)?;
        let output = self
            .workspaces
            .get(&window.workspace_id?)?
            .output
            .as_ref()?;
        let logical = self.outputs.get(output)?.logical?;
        let height = logical.height.checked_sub(self.bar_height)?;
        let (w, h) = window.layout.tile_size;
        if logical.width == 0 || height == 0 || !(w > 0.0 && h > 0.0) {
            return None;
        }
        Some([
            TileDimension {
                available: f64::from(logical.width),
                tile: w,
                client: window.layout.window_size.0,
            },
            TileDimension {
                available: f64::from(height),
                tile: h,
                client: window.layout.window_size.1,
            },
        ])
    }

    pub fn ready(&self) -> bool {
        self.got_workspaces && self.got_windows
    }

    fn bump_focus_revision(&mut self) {
        self.focus_revision = self.focus_revision.wrapping_add(1);
    }

    pub fn on_connected(&mut self, identity: SocketIdentity) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.epoch = 1;
        }
        self.connected = true;
        self.socket_identity = Some(identity);
        self.connection_error = None;
        self.got_workspaces = false;
        self.got_windows = false;
    }

    pub fn forget_layout(&mut self) {
        self.undo = None;
        self.split_pair = None;
    }

    pub fn reset_on_disconnect(&mut self, message: impl Into<String>) {
        self.resize_steps = [None, None];
        self.workspaces.clear();
        self.windows.clear();
        self.casts.clear();
        self.overview_open = false;
        self.config_failed = false;
        self.got_workspaces = false;
        self.got_windows = false;
        self.connected = false;
        self.socket_identity = None;
        self.last_ordinary_ws.clear();
        self.forget_layout();
        self.last_screenshot = None;
        self.connection_error = Some(message.into());
    }

    pub fn apply_outputs(&mut self, outputs: Outputs) {
        fn geometry(outputs: &Outputs) -> BTreeMap<String, Option<(i32, i32, u32, u32)>> {
            outputs
                .iter()
                .map(|(name, output)| {
                    (
                        name.clone(),
                        output.logical.map(|l| (l.x, l.y, l.width, l.height)),
                    )
                })
                .collect()
        }

        let changed = self.outputs_loaded && geometry(&self.outputs) != geometry(&outputs);
        if changed {
            self.forget_layout();
        }
        self.outputs = outputs;
        self.outputs_loaded = true;
    }

    pub fn apply_event(&mut self, event: Event) {
        match event {
            Event::WorkspacesChanged { workspaces } => {
                self.workspaces = plan::workspaces_map(workspaces);
                self.got_workspaces = true;
                self.sync_last_ordinary();
            }
            Event::WorkspaceUrgencyChanged { id, urgent } => {
                if let Some(ws) = self.workspaces.get_mut(&id) {
                    ws.is_urgent = urgent;
                }
            }
            Event::WorkspaceActivated { id, focused } => {
                let Some(target) = self.workspaces.get(&id).cloned() else {
                    return;
                };
                if focused {
                    self.bump_focus_revision();
                }
                let output = target.output.clone();
                for ws in self.workspaces.values_mut() {
                    if ws.output == output && output.is_some() {
                        ws.is_active = ws.id == id;
                    }
                    if focused {
                        ws.is_focused = ws.id == id;
                    }
                }
                if (target.is_active || target.id == id)
                    && let Some(out) = output
                    && target.name.as_deref() != Some(plan::SCRATCHPAD_WORKSPACE)
                {
                    self.last_ordinary_ws.insert(out, id);
                }
            }
            Event::WorkspaceActiveWindowChanged {
                workspace_id,
                active_window_id,
            } => {
                if let Some(ws) = self.workspaces.get_mut(&workspace_id)
                    && ws.active_window_id != active_window_id
                {
                    ws.active_window_id = active_window_id;
                    self.bump_focus_revision();
                }
            }
            Event::WindowsChanged { windows } => {
                let before = plan::focused_window_id(&self.windows);
                self.windows = plan::windows_map(windows);
                self.got_windows = true;
                if plan::focused_window_id(&self.windows) != before {
                    self.bump_focus_revision();
                }
            }
            Event::WindowOpenedOrChanged { window } => {
                let before = plan::focused_window_id(&self.windows);
                if window.is_focused {
                    for other in self.windows.values_mut() {
                        other.is_focused = false;
                    }
                }
                self.windows.insert(window.id, window);
                if plan::focused_window_id(&self.windows) != before {
                    self.bump_focus_revision();
                }
            }
            Event::WindowClosed { id } => {
                let before = plan::focused_window_id(&self.windows);
                self.windows.remove(&id);
                if self.split_pair.is_some_and(|pair| pair.ids.contains(&id)) {
                    self.split_pair = None;
                }
                if plan::focused_window_id(&self.windows) != before {
                    self.bump_focus_revision();
                }
            }
            Event::WindowFocusChanged { id } => {
                self.bump_focus_revision();
                for window in self.windows.values_mut() {
                    window.is_focused = Some(window.id) == id;
                }
            }
            Event::WindowFocusTimestampChanged {
                id,
                focus_timestamp,
            } => {
                if let Some(window) = self.windows.get_mut(&id) {
                    window.focus_timestamp = focus_timestamp;
                }
            }
            Event::WindowUrgencyChanged { id, urgent } => {
                if let Some(window) = self.windows.get_mut(&id) {
                    window.is_urgent = urgent;
                }
            }
            Event::WindowLayoutsChanged { changes } => {
                for (id, layout) in changes {
                    if let Some(window) = self.windows.get_mut(&id) {
                        window.layout = layout;
                    }
                }
            }
            Event::KeyboardLayoutsChanged { .. } | Event::KeyboardLayoutSwitched { .. } => {}
            Event::OverviewOpenedOrClosed { is_open } => {
                self.overview_open = is_open;
            }
            Event::ConfigLoaded { failed } => {
                self.config_failed = failed;
            }
            Event::ScreenshotCaptured { path } => {
                self.last_screenshot = path;
            }
            Event::CastsChanged { casts } => {
                self.casts = casts.into_iter().map(|c| (c.stream_id, c)).collect();
            }
            Event::CastStartedOrChanged { cast } => {
                self.casts.insert(cast.stream_id, cast);
            }
            Event::CastStopped { stream_id } => {
                self.casts.remove(&stream_id);
            }
        }
    }

    fn sync_last_ordinary(&mut self) {
        self.last_ordinary_ws.retain(|output, id| {
            self.workspaces.get(id).is_some_and(|ws| {
                ws.output.as_deref() == Some(output.as_str())
                    && ws.name.as_deref() != Some(plan::SCRATCHPAD_WORKSPACE)
            })
        });
        let outputs: BTreeSet<String> = self
            .workspaces
            .values()
            .filter_map(|ws| ws.output.clone())
            .collect();
        for output in outputs {
            let active_ordinary = self
                .workspaces
                .values()
                .find(|ws| {
                    ws.output.as_deref() == Some(output.as_str())
                        && ws.is_active
                        && ws.name.as_deref() != Some(plan::SCRATCHPAD_WORKSPACE)
                })
                .map(|ws| ws.id);
            if let Some(id) = active_ordinary {
                self.last_ordinary_ws.insert(output, id);
            }
        }
    }

    #[allow(dead_code)]
    pub fn casting_windows(&self) -> BTreeSet<u64> {
        self.casts
            .values()
            .filter_map(|cast| match &cast.target {
                CastTarget::Window { id } => Some(*id),
                _ => None,
            })
            .collect()
    }

    #[allow(dead_code)]
    pub fn cast_sessions_for_window(&self, window_id: u64) -> Vec<u64> {
        let mut sessions: Vec<u64> = self
            .casts
            .values()
            .filter(|cast| matches!(&cast.target, CastTarget::Window { id } if *id == window_id))
            .map(|cast| cast.session_id)
            .collect();
        sessions.sort_unstable();
        sessions.dedup();
        sessions
    }

    pub fn undo_valid(&self) -> bool {
        let Some(record) = &self.undo else {
            return false;
        };
        self.undo_record_valid(record, &self.windows)
    }

    pub fn undo_record_valid(&self, record: &UndoRecord, windows: &Windows) -> bool {
        if !plan::grouping_preserved(&record.before, &record.after) {
            return false;
        }
        if let UndoKind::SplitRight { client_widths } = record.kind
            && client_widths.iter().any(|r| {
                windows
                    .get(&r.id)
                    .is_none_or(|w| w.layout.window_size.0 != r.after)
            })
        {
            return false;
        }
        let ids: Vec<u64> = record.after.workspaces.keys().copied().collect();
        let actual = plan::layout_snap(windows, &self.workspaces, &self.outputs, &ids);
        plan::layout_snaps_match(&actual, &record.after, true)
    }

    #[allow(dead_code)]
    pub fn workspace(&self, id: u64) -> Option<&Workspace> {
        self.workspaces.get(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use niri_ipc::{
        CastKind, CastTarget, LogicalOutput, Mode, Output, Transform, Window, WindowLayout,
        Workspace,
    };

    fn workspace(id: u64, idx: u8, output: &str, name: Option<&str>, active: bool) -> Workspace {
        Workspace {
            id,
            idx,
            name: name.map(str::to_string),
            output: Some(output.to_string()),
            is_urgent: false,
            is_active: active,
            is_focused: active,
            active_window_id: None,
        }
    }

    fn window(id: u64, ws: u64, col: usize, tile: usize) -> Window {
        Window {
            id,
            title: Some(format!("Window {id}")),
            app_id: Some("app".into()),
            pid: None,
            workspace_id: Some(ws),
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            layout: WindowLayout {
                pos_in_scrolling_layout: Some((col, tile)),
                tile_size: (100.0, 100.0),
                window_size: (100, 100),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: None,
        }
    }

    fn output(name: &str, width: u32) -> Output {
        Output {
            name: name.into(),
            make: "Test".into(),
            model: "Panel".into(),
            serial: None,
            physical_size: None,
            modes: vec![Mode {
                width: 1920,
                height: 1080,
                refresh_rate: 60000,
                is_preferred: true,
            }],
            current_mode: Some(0),
            is_custom_mode: false,
            vrr_supported: false,
            vrr_enabled: false,
            logical: Some(LogicalOutput {
                x: 0,
                y: 0,
                width,
                height: 1000,
                scale: 1.0,
                transform: Transform::Normal,
            }),
        }
    }

    fn cast(stream: u64, session: u64, target: CastTarget) -> Cast {
        Cast {
            stream_id: stream,
            session_id: session,
            kind: CastKind::PipeWire,
            target,
            is_dynamic_target: false,
            is_active: true,
            pid: None,
            pw_node_id: None,
        }
    }

    #[test]
    fn events_tolerate_unknown_ids_and_track_focus_and_urgency() {
        let mut state = NiriState::default();
        state.apply_event(Event::WindowClosed { id: 99 });
        state.apply_event(Event::WindowFocusChanged { id: Some(5) });
        state.apply_event(Event::WindowUrgencyChanged {
            id: 5,
            urgent: true,
        });
        state.apply_event(Event::WorkspaceActivated {
            id: 99,
            focused: true,
        });
        assert!(state.windows.is_empty());

        state.apply_event(Event::WindowsChanged {
            windows: vec![window(1, 10, 1, 1), window(2, 10, 2, 1)],
        });
        state.apply_event(Event::WorkspaceActiveWindowChanged {
            workspace_id: 10,
            active_window_id: Some(1),
        });
        state.apply_event(Event::WindowUrgencyChanged {
            id: 1,
            urgent: true,
        });
        state.apply_event(Event::WindowFocusChanged { id: Some(2) });
        assert!(!state.windows[&1].is_focused);
        assert!(state.windows[&2].is_focused);
        assert!(state.windows[&1].is_urgent);

        state.apply_event(Event::WindowLayoutsChanged {
            changes: vec![(
                2,
                WindowLayout {
                    pos_in_scrolling_layout: Some((3, 1)),
                    tile_size: (300.0, 100.0),
                    window_size: (300, 100),
                    tile_pos_in_workspace_view: None,
                    window_offset_in_tile: (0.0, 0.0),
                },
            )],
        });
        assert_eq!(
            state.windows[&2].layout.pos_in_scrolling_layout,
            Some((3, 1))
        );
    }

    #[test]
    fn terminal_workspace_activation_keeps_usual_workspace() {
        let mut state = NiriState::default();
        state.apply_outputs(
            [("eDP-1".to_string(), output("eDP-1", 1000))]
                .into_iter()
                .collect(),
        );
        state.apply_event(Event::WorkspacesChanged {
            workspaces: vec![
                workspace(10, 1, "eDP-1", None, true),
                workspace(11, 2, "eDP-1", Some("terminal"), false),
            ],
        });
        state.apply_event(Event::WindowsChanged {
            windows: vec![window(1, 10, 1, 1), window(2, 11, 1, 1)],
        });
        assert_eq!(state.last_ordinary_ws.get("eDP-1"), Some(&10));
        // F1 terminal becomes active: the usual workspace remains recorded.
        state.apply_event(Event::WorkspaceActivated {
            id: 11,
            focused: true,
        });
        assert_eq!(state.last_ordinary_ws.get("eDP-1"), Some(&10));
        assert!(state.workspaces[&11].is_active);
        assert!(!state.workspaces[&10].is_active);
        // Returning to the ordinary workspace updates the record.
        state.apply_event(Event::WorkspaceActivated {
            id: 10,
            focused: true,
        });
        assert_eq!(state.last_ordinary_ws.get("eDP-1"), Some(&10));
    }

    #[test]
    fn casts_mark_window_targets_and_collect_sessions() {
        let mut state = NiriState::default();
        state.apply_event(Event::CastsChanged {
            casts: vec![
                cast(1, 100, CastTarget::Window { id: 7 }),
                cast(
                    2,
                    100,
                    CastTarget::Output {
                        name: "eDP-1".into(),
                    },
                ),
                cast(3, 101, CastTarget::Window { id: 7 }),
            ],
        });
        assert!(state.casting_windows().contains(&7));
        assert_eq!(state.cast_sessions_for_window(7), vec![100, 101]);
        state.apply_event(Event::CastStopped { stream_id: 3 });
        assert_eq!(state.cast_sessions_for_window(7), vec![100]);
        state.apply_event(Event::CastsChanged { casts: vec![] });
        assert!(state.casting_windows().is_empty());
    }

    #[test]
    fn undo_validity_requires_matching_layout_and_preserved_grouping() {
        let mut state = NiriState::default();
        state.apply_outputs(
            [("eDP-1".to_string(), output("eDP-1", 1000))]
                .into_iter()
                .collect(),
        );
        state.apply_event(Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, "eDP-1", None, true)],
        });
        state.apply_event(Event::WindowsChanged {
            windows: vec![window(1, 10, 1, 1), window(2, 10, 2, 1)],
        });
        let before = plan::layout_snap(&state.windows, &state.workspaces, &state.outputs, &[10]);
        state
            .windows
            .get_mut(&1)
            .unwrap()
            .layout
            .pos_in_scrolling_layout = Some((2, 1));
        state
            .windows
            .get_mut(&2)
            .unwrap()
            .layout
            .pos_in_scrolling_layout = Some((1, 1));
        let after = plan::layout_snap(&state.windows, &state.workspaces, &state.outputs, &[10]);
        state.undo = Some(UndoRecord {
            kind: UndoKind::Split,
            before: before.clone(),
            after: after.clone(),
            affected_ids: vec![1, 2],
            moved_members: Vec::new(),
            moved_original_index: None,
        });
        assert!(state.undo_valid());
        // Width drift invalidates.
        state.windows.get_mut(&1).unwrap().layout.tile_size.0 = 800.0;
        assert!(!state.undo_valid());
        state.windows.get_mut(&1).unwrap().layout.tile_size.0 = 100.0;
        assert!(state.undo_valid());
        // Another focus does not invalidate; layout still matches.
        state.apply_event(Event::WindowFocusChanged { id: Some(2) });
        assert!(state.undo_valid());
        // Merging columns changes grouping, so undo is not offered.
        state
            .windows
            .get_mut(&1)
            .unwrap()
            .layout
            .pos_in_scrolling_layout = Some((1, 2));
        assert!(!state.undo_valid());
        state.undo = None;
        assert!(!state.undo_valid());
    }

    #[test]
    fn focus_revision_changes_for_a_c_a_transitions_even_with_same_final_id() {
        let mut state = NiriState::default();
        let mut a = window(1, 10, 1, 1);
        a.is_focused = true;
        let c = window(3, 10, 2, 1);
        state.apply_event(Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, "eDP-1", None, true)],
        });
        state.apply_event(Event::WindowsChanged {
            windows: vec![a, c],
        });
        let before = state.focus_revision;
        // Coalesced burst before one publish: A -> C -> A ends on the same ID.
        state.apply_event(Event::WindowFocusChanged { id: Some(3) });
        state.apply_event(Event::WindowFocusChanged { id: Some(1) });
        assert_eq!(plan::focused_window_id(&state.windows), Some(1));
        assert_ne!(state.focus_revision, before);
        let after_restore = state.focus_revision;
        state.apply_event(Event::WindowFocusChanged { id: None });
        assert_ne!(state.focus_revision, after_restore);
    }

    #[test]
    fn connect_increments_nonzero_epoch_and_disconnect_clears_identity() {
        let mut state = NiriState::default();
        let id = SocketIdentity { dev: 1, ino: 2 };
        state.on_connected(id);
        assert_eq!(state.epoch, 1);
        assert!(state.connected);
        assert_eq!(state.socket_identity, Some(id));
        state.on_connected(id);
        assert_eq!(state.epoch, 2);
        state.reset_on_disconnect("lost");
        assert_eq!(state.epoch, 2);
        assert!(!state.connected);
        assert_eq!(state.socket_identity, None);
        state.on_connected(id);
        assert_eq!(state.epoch, 3);
    }

    #[test]
    fn disconnect_clears_snapshots_and_sets_error() {
        let mut state = NiriState::default();
        state.apply_event(Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, "eDP-1", None, true)],
        });
        state.apply_event(Event::WindowsChanged {
            windows: vec![window(1, 10, 1, 1)],
        });
        state.apply_event(Event::OverviewOpenedOrClosed { is_open: true });
        state.reset_on_disconnect("Niri IPC connection lost");
        assert!(state.windows.is_empty());
        assert!(state.workspaces.is_empty());
        assert!(!state.ready());
        assert!(!state.overview_open);
        assert_eq!(
            state.connection_error.as_deref(),
            Some("Niri IPC connection lost")
        );
    }
}
