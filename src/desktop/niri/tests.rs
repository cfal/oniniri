use super::*;
use crate::model::{Config, Context, Settings};
use niri_ipc::{
    Action, Event, LogicalOutput, Mode, ModeToSet, Output, OutputAction, OutputConfigChanged,
    Reply, Request, Response, SizeChange, Transform, Window, WindowLayout, Workspace,
    WorkspaceReferenceArg,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

fn desktop_cmd(verb: &str, target: &str) -> crate::model::Command {
    crate::model::Command::new(Service::Desktop, verb, target)
}

fn output_named(name: &str, x: i32, width: u32) -> Output {
    Output {
        name: name.into(),
        make: "Test".into(),
        model: "Panel".into(),
        serial: None,
        physical_size: None,
        modes: vec![
            Mode {
                width: 1920,
                height: 1080,
                refresh_rate: 60000,
                is_preferred: true,
            },
            Mode {
                width: 1920,
                height: 1080,
                refresh_rate: 120000,
                is_preferred: false,
            },
        ],
        current_mode: Some(0),
        is_custom_mode: false,
        vrr_supported: false,
        vrr_enabled: false,
        logical: Some(LogicalOutput {
            x,
            y: 0,
            width,
            height: 1080,
            scale: 1.0,
            transform: Transform::Normal,
        }),
    }
}

fn workspace(id: u64, idx: u8, output: &str, active: bool) -> Workspace {
    Workspace {
        id,
        idx,
        name: None,
        output: Some(output.into()),
        is_urgent: false,
        is_active: active,
        is_focused: active,
        active_window_id: None,
    }
}

fn window(id: u64, app: &str, ws: u64, col: usize, tile: usize) -> Window {
    Window {
        id,
        title: Some(format!("Title {id}")),
        app_id: Some(app.into()),
        pid: None,
        workspace_id: Some(ws),
        is_focused: false,
        is_floating: false,
        is_urgent: false,
        layout: WindowLayout {
            pos_in_scrolling_layout: Some((col, tile)),
            tile_size: (900.0, 1080.0),
            window_size: (900, 1080),
            tile_pos_in_workspace_view: None,
            window_offset_in_tile: (0.0, 0.0),
        },
        focus_timestamp: None,
    }
}

#[test]
fn backend_provides_a_send_worker_and_the_session_logout_command() {
    let (settings_tx, settings_rx) = tokio::sync::watch::channel(Settings::default());
    let (updates_tx, _updates_rx) = tokio::sync::watch::channel(Default::default());
    let (_commands_tx, commands_rx) = tokio::sync::mpsc::channel(1);
    let ctx = Context {
        settings: settings_rx,
        updates: updates_tx,
        commands: commands_rx,
    };
    let future = (BACKEND.run)(ctx);
    assert_eq!(BACKEND.logout.program, "niri");
    assert_eq!(
        BACKEND.logout.args,
        ["msg", "action", "quit", "--skip-confirmation"]
    );
    fn assert_send<T: Send>(_: &T) {}
    assert_send(&future);
    drop(future);
    drop(settings_tx);
}

#[derive(Clone)]
struct EventSession {
    events: Vec<Event>,
    delay_ms: u64,
    close_after_ms: Option<u64>,
}

#[derive(Clone)]
struct MockOptions {
    events: Vec<Event>,
    event_script: Vec<EventSession>,
    outputs: HashMap<String, Output>,
    workspaces: Vec<Workspace>,
    windows: Vec<Window>,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            events: Vec::new(),
            event_script: Vec::new(),
            outputs: [("eDP-1".to_string(), output_named("eDP-1", 0, 1800))]
                .into_iter()
                .collect(),
            workspaces: vec![workspace(10, 1, "eDP-1", true)],
            windows: vec![window(1, "Editor", 10, 1, 1)],
        }
    }
}

#[derive(Clone)]
struct MockState {
    options: MockOptions,
    event_script: Arc<Mutex<VecDeque<EventSession>>>,
    actions: Arc<Mutex<Vec<Action>>>,
}

impl MockState {
    fn actions(&self) -> Vec<Action> {
        self.actions.lock().unwrap().clone()
    }
}

async fn start_mock(
    options: MockOptions,
) -> (TempDir, PathBuf, MockState, tokio::task::JoinHandle<()>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("niri.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let event_script = Arc::new(Mutex::new(options.event_script.clone().into()));
    let state = MockState {
        options,
        event_script,
        actions: Arc::new(Mutex::new(Vec::new())),
    };
    let server_state = state.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let state = server_state.clone();
            tokio::spawn(async move {
                handle_mock_connection(stream, state).await;
            });
        }
    });
    (dir, path, state, handle)
}

async fn handle_mock_connection(stream: UnixStream, state: MockState) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    loop {
        let mut line = String::new();
        match tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => return,
            Ok(Ok(_)) => {}
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if value.as_str() == Some("EventStream") {
            let scripted = state.event_script.lock().unwrap().pop_front();
            let _ = write_half.write_all(b"{\"Ok\":\"Handled\"}\n").await;
            let (events, delay_ms, close_after_ms) = match scripted {
                Some(session) => (session.events, session.delay_ms, session.close_after_ms),
                None => (state.options.events.clone(), 0, None),
            };
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            for event in &events {
                let line = serde_json::to_string(event).unwrap() + "\n";
                let _ = write_half.write_all(line.as_bytes()).await;
            }
            // The client half-closes its write side after EventStream, which is
            // expected; keep our write side open until the test shuts down or
            // this session intentionally disconnects.
            tokio::time::sleep(Duration::from_millis(close_after_ms.unwrap_or(60_000))).await;
            return;
        }
        let request: Request = match serde_json::from_value(value) {
            Ok(request) => request,
            Err(_) => continue,
        };
        let reply = match request {
            Request::Outputs => serde_json::json!({
                "Ok": {"Outputs": state.options.outputs}
            }),
            Request::Workspaces => serde_json::json!({
                "Ok": {"Workspaces": state.options.workspaces}
            }),
            Request::Windows => serde_json::json!({
                "Ok": {"Windows": state.options.windows}
            }),
            Request::Action(action) => {
                state.actions.lock().unwrap().push(action);
                serde_json::json!({"Ok": "Handled"})
            }
            _ => serde_json::json!({"Ok": "Handled"}),
        };
        let line = serde_json::to_string(&reply).unwrap() + "\n";
        if write_half.write_all(line.as_bytes()).await.is_err() {
            return;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_publishes_full_view_watches_settings_and_exits_on_closed_channel() {
    let mut editor = window(1, "Editor", 10, 1, 1);
    editor.is_focused = true;
    let other = window(2, "Other", 10, 2, 1);

    let options = MockOptions {
        events: vec![
            Event::WorkspacesChanged {
                workspaces: vec![workspace(10, 1, "eDP-1", true)],
            },
            Event::WindowsChanged {
                windows: vec![editor, other],
            },
            Event::OverviewOpenedOrClosed { is_open: false },
            Event::ConfigLoaded { failed: false },
            Event::CastsChanged { casts: vec![] },
        ],
        ..Default::default()
    };
    let (_dir, path, _mock, server) = start_mock(options).await;

    let (settings_tx, settings_rx) = tokio::sync::watch::channel(Settings::default());
    let (updates_tx, mut updates_rx) = tokio::sync::watch::channel(Default::default());
    let (commands_tx, commands_rx) = tokio::sync::mpsc::channel(8);
    let ctx = Context {
        settings: settings_rx,
        updates: updates_tx,
        commands: commands_rx,
    };
    let task = tokio::spawn(run_with_source(ctx, SocketSource::Fixed(path)));

    let view = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let snapshot = updates_rx.borrow_and_update().clone();
            if snapshot.screens.len() == 1 && snapshot.screens[0].tasks.len() == 2 {
                return snapshot;
            }
            if updates_rx.changed().await.is_err() {
                panic!("updates channel closed");
            }
        }
    })
    .await
    .expect("view with tasks was not published");
    assert_eq!(view.screens[0].name, "eDP-1");
    assert_eq!(view.screens[0].tasks[0].title, "Title 1");
    assert!(view.items.is_empty());
    assert!(
        view.screens[0]
            .rates
            .iter()
            .any(|item| item.text == "60 Hz")
    );
    assert!(view.panels.contains_key("window-1"));
    assert!(view.error.is_none());

    let settings = Settings {
        config: Arc::new(Config {
            hidden_apps: vec!["Other".to_string()],
            ..Default::default()
        }),
        ..Default::default()
    };
    settings_tx.send(settings).unwrap();
    let filtered = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let snapshot = updates_rx.borrow_and_update().clone();
            if snapshot.screens.len() == 1 && snapshot.screens[0].tasks.len() == 1 {
                return snapshot;
            }
            if updates_rx.changed().await.is_err() {
                panic!("updates channel closed");
            }
        }
    })
    .await
    .expect("settings change did not update tasks");
    assert_eq!(filtered.screens[0].tasks[0].id, 1);

    drop(commands_tx);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("run did not exit on closed command channel")
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn run_exits_on_closed_channel_without_a_socket() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.sock");
    let (settings_tx, settings_rx) = tokio::sync::watch::channel(Settings::default());
    let (updates_tx, _updates_rx) = tokio::sync::watch::channel(Default::default());
    let (commands_tx, commands_rx) = tokio::sync::mpsc::channel(1);
    drop(commands_tx);
    let ctx = Context {
        settings: settings_rx,
        updates: updates_tx,
        commands: commands_rx,
    };
    tokio::time::timeout(
        Duration::from_secs(2),
        run_with_source(ctx, SocketSource::Fixed(path)),
    )
    .await
    .expect("run did not exit when commands closed");
    drop(settings_tx);
}

// ---------------------------------------------------------------------------
// Stateful fake Niri layout used to exercise command planning end to end.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SimWindow {
    title: String,
    app_id: String,
    workspace: u64,
    floating: bool,
    urgent: bool,
}

#[derive(Clone)]
struct LayoutModel {
    outputs: BTreeMap<String, Output>,
    workspaces: BTreeMap<u64, Workspace>,
    windows: BTreeMap<u64, SimWindow>,
    columns: BTreeMap<u64, Vec<Vec<u64>>>,
    widths: BTreeMap<u64, f64>,
    gap: f64,
    focused: Option<u64>,
    prev_focus: Option<u64>,
    actions: Vec<Action>,
    output_requests: Vec<(String, OutputAction)>,
    reject_focus: bool,
    reject_focus_id: Option<u64>,
    reject_move_index: bool,
    reject_set_width: bool,
    steal_focus_after_focus: Option<u64>,
    steal_focus_on_display: Option<u64>,
    close_after_focus: bool,
    close_after_set_width: Option<u64>,
    steal_focus_on_set_width: Option<u64>,
    resize_other_on_set_width: Option<(u64, f64)>,
    restore_focus_after_windows_reads: Option<(u64, usize)>,
    delay_width_apply_reads: usize,
    pending_widths: Vec<(u64, f64, usize)>,
    swap_after_move_index: Option<(u64, u64)>,
    swap_on_focus: Option<(u64, u64, u64)>,
    resize_on_move_index: Option<(u64, f64)>,
}

impl LayoutModel {
    fn new() -> Self {
        let mut outputs = BTreeMap::new();
        outputs.insert("eDP-1".to_string(), output_named("eDP-1", 0, 1000));
        let mut workspaces = BTreeMap::new();
        workspaces.insert(10, workspace(10, 1, "eDP-1", true));
        Self {
            outputs,
            workspaces,
            windows: BTreeMap::new(),
            columns: BTreeMap::new(),
            widths: BTreeMap::new(),
            gap: 0.0,
            focused: None,
            prev_focus: None,
            actions: Vec::new(),
            output_requests: Vec::new(),
            reject_focus: false,
            reject_focus_id: None,
            reject_move_index: false,
            reject_set_width: false,
            steal_focus_after_focus: None,
            steal_focus_on_display: None,
            close_after_focus: false,
            close_after_set_width: None,
            steal_focus_on_set_width: None,
            resize_other_on_set_width: None,
            restore_focus_after_windows_reads: None,
            delay_width_apply_reads: 0,
            pending_widths: Vec::new(),
            swap_after_move_index: None,
            swap_on_focus: None,
            resize_on_move_index: None,
        }
    }

    fn add_output(&mut self, output: Output) {
        self.outputs.insert(output.name.clone(), output);
    }

    fn add_workspace(&mut self, ws: Workspace) {
        self.workspaces.insert(ws.id, ws);
    }

    fn set_columns(&mut self, ws: u64, columns: Vec<Vec<u64>>) {
        for column in &columns {
            for id in column {
                let meta = self.windows.entry(*id).or_insert_with(|| SimWindow {
                    title: format!("Window {id}"),
                    app_id: format!("app{id}"),
                    workspace: ws,
                    floating: false,
                    urgent: false,
                });
                meta.workspace = ws;
                self.widths.entry(*id).or_insert(1.0);
            }
        }
        self.columns.insert(ws, columns);
    }

    fn add_named_window(&mut self, id: u64, app_id: &str) {
        self.windows.insert(
            id,
            SimWindow {
                title: format!("Window {id}"),
                app_id: app_id.to_string(),
                workspace: 10,
                floating: false,
                urgent: false,
            },
        );
        self.widths.entry(id).or_insert(1.0);
    }

    fn set_focus(&mut self, id: Option<u64>) {
        self.focused = id;
    }

    fn set_width(&mut self, id: u64, share: f64) {
        self.widths.insert(id, share);
    }

    fn clear_actions(&mut self) {
        self.actions.clear();
    }

    fn workspace_width(&self, ws: u64) -> f64 {
        self.workspaces
            .get(&ws)
            .and_then(|ws| ws.output.as_deref())
            .and_then(|name| self.outputs.get(name))
            .and_then(|output| output.logical)
            .map(|logical| logical.width as f64)
            .unwrap_or(1000.0)
    }

    fn find_column(&self, id: u64) -> Option<(u64, usize)> {
        for (ws, columns) in &self.columns {
            for (slot, column) in columns.iter().enumerate() {
                if column.contains(&id) {
                    return Some((*ws, slot));
                }
            }
        }
        None
    }

    fn build_windows(&self) -> Vec<Window> {
        let mut result = Vec::new();
        for (ws, columns) in &self.columns {
            let output_width = self.workspace_width(*ws);
            for (slot, column) in columns.iter().enumerate() {
                for (tile, id) in column.iter().enumerate() {
                    let Some(meta) = self.windows.get(id) else {
                        continue;
                    };
                    if meta.floating {
                        continue;
                    }
                    let share = self.widths.get(id).copied().unwrap_or(1.0);
                    let tile_width = share * output_width;
                    result.push(Window {
                        id: *id,
                        title: Some(meta.title.clone()),
                        app_id: Some(meta.app_id.clone()),
                        pid: None,
                        workspace_id: Some(*ws),
                        is_focused: self.focused == Some(*id),
                        is_floating: false,
                        is_urgent: meta.urgent,
                        layout: WindowLayout {
                            pos_in_scrolling_layout: Some((slot + 1, tile + 1)),
                            tile_size: (tile_width, 1000.0),
                            window_size: (tile_width as i32, 1000),
                            tile_pos_in_workspace_view: None,
                            window_offset_in_tile: (0.0, 0.0),
                        },
                        focus_timestamp: None,
                    });
                }
            }
        }
        for (id, meta) in &self.windows {
            if meta.floating && self.find_column(*id).is_none() {
                result.push(Window {
                    id: *id,
                    title: Some(meta.title.clone()),
                    app_id: Some(meta.app_id.clone()),
                    pid: None,
                    workspace_id: Some(meta.workspace),
                    is_focused: self.focused == Some(*id),
                    is_floating: true,
                    is_urgent: meta.urgent,
                    layout: WindowLayout {
                        pos_in_scrolling_layout: None,
                        tile_size: (500.0, 400.0),
                        window_size: (500, 400),
                        tile_pos_in_workspace_view: None,
                        window_offset_in_tile: (0.0, 0.0),
                    },
                    focus_timestamp: None,
                });
            }
        }
        result
    }

    fn apply_window_width(&mut self, id: u64, share: f64) {
        let members = self
            .find_column(id)
            .and_then(|(ws, slot)| {
                self.columns
                    .get(&ws)
                    .and_then(|columns| columns.get(slot))
                    .cloned()
            })
            .unwrap_or_else(|| vec![id]);
        for member in members {
            self.widths.insert(member, share);
        }
    }

    fn advance_pending_widths(&mut self) {
        if self.pending_widths.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_widths);
        let mut ready = Vec::new();
        for (id, share, remaining) in pending {
            if remaining <= 1 {
                ready.push((id, share));
            } else {
                self.pending_widths.push((id, share, remaining - 1));
            }
        }
        for (id, share) in ready {
            self.apply_window_width(id, share);
        }
    }

    fn swap_columns(&mut self, a: u64, b: u64) {
        let Some((ws_a, slot_a)) = self.find_column(a) else {
            return;
        };
        let Some((ws_b, slot_b)) = self.find_column(b) else {
            return;
        };
        if ws_a == ws_b
            && let Some(columns) = self.columns.get_mut(&ws_a)
        {
            columns.swap(slot_a, slot_b);
        }
    }

    fn remove_window_state(&mut self, id: u64) {
        if let Some((ws, slot)) = self.find_column(id)
            && let Some(columns) = self.columns.get_mut(&ws)
        {
            columns[slot].retain(|member| *member != id);
            if columns[slot].is_empty() {
                columns.remove(slot);
            }
        }
        self.windows.remove(&id);
        if self.focused == Some(id) {
            self.focused = None;
        }
    }

    fn handle_action(&mut self, action: Action) -> Result<(), String> {
        self.actions.push(action.clone());
        match action {
            Action::FocusWindow { id } => {
                if self.reject_focus || self.reject_focus_id == Some(id) {
                    return Err("focus rejected".to_string());
                }
                if self.windows.contains_key(&id) {
                    self.prev_focus = self.focused;
                    self.focused = Some(id);
                    if self.close_after_focus {
                        self.remove_window_state(id);
                    }
                    if let Some(steal) = self.steal_focus_after_focus
                        && self.windows.contains_key(&steal)
                    {
                        self.focused = Some(steal);
                    }
                }
                if let Some((focus_target, a, b)) = self.swap_on_focus
                    && id == focus_target
                {
                    self.swap_on_focus = None;
                    self.swap_columns(a, b);
                }
                return Ok(());
            }
            Action::FocusWindowPrevious {} => {
                if let Some(prev) = self.prev_focus.take() {
                    self.focused = Some(prev);
                }
            }
            Action::CloseWindow { id: Some(id) } => {
                self.remove_window_state(id);
            }
            Action::SetColumnDisplay { .. } => {
                if let Some(focus) = self.steal_focus_on_display.take() {
                    self.focused = Some(focus);
                }
            }
            Action::SetWindowWidth {
                id: Some(id),
                change,
            } => {
                if self.reject_set_width {
                    return Err("width rejected".to_string());
                }
                let share = match change {
                    SizeChange::SetProportion(percent) => {
                        let output = self.workspace_width(self.windows[&id].workspace);
                        ((output - self.gap) * percent / 100.0 - self.gap) / output
                    }
                    SizeChange::SetFixed(width) => {
                        f64::from(width) / self.workspace_width(self.windows[&id].workspace)
                    }
                    _ => panic!("unexpected relative width"),
                };
                if self.delay_width_apply_reads == 0 {
                    self.apply_window_width(id, share);
                } else {
                    self.pending_widths
                        .push((id, share, self.delay_width_apply_reads));
                }
                if let Some(close_id) = self.close_after_set_width.take() {
                    self.remove_window_state(close_id);
                }
                if let Some(steal_id) = self.steal_focus_on_set_width.take()
                    && self.windows.contains_key(&steal_id)
                {
                    self.focused = Some(steal_id);
                }
                if let Some((resize_id, share)) = self.resize_other_on_set_width.take() {
                    self.widths.insert(resize_id, share);
                }
                return Ok(());
            }
            Action::MaximizeWindowToEdges { id: Some(id) } => {
                self.widths.insert(id, 1.0);
            }
            Action::SetColumnWidth {
                change: SizeChange::SetProportion(percent),
            } => {
                if let Some(focused) = self.focused
                    && let Some((ws, slot)) = self.find_column(focused)
                    && let Some(column) = self.columns.get(&ws).and_then(|c| c.get(slot)).cloned()
                {
                    for member in column {
                        self.widths.insert(member, percent / 100.0);
                    }
                }
            }
            Action::ConsumeOrExpelWindowRight { id: Some(id) } => {
                if let Some((ws, slot)) = self.find_column(id)
                    && let Some(columns) = self.columns.get_mut(&ws)
                {
                    if columns[slot].len() > 1 {
                        columns[slot].retain(|member| *member != id);
                        columns.insert(slot + 1, vec![id]);
                    } else if slot + 1 < columns.len() {
                        let next = columns.remove(slot + 1);
                        columns[slot].extend(next);
                    }
                }
            }
            Action::ConsumeWindowIntoColumn {} => {
                if let Some(focused) = self.focused
                    && let Some((ws, slot)) = self.find_column(focused)
                {
                    let dest_width = self.columns.get(&ws).and_then(|cols| {
                        cols.get(slot)
                            .and_then(|col| col.first().and_then(|id| self.widths.get(id)).copied())
                    });
                    let moved = self.columns.get_mut(&ws).and_then(|columns| {
                        if slot + 1 < columns.len() {
                            let moved = columns[slot + 1].remove(0);
                            if columns[slot + 1].is_empty() {
                                columns.remove(slot + 1);
                            }
                            columns[slot].push(moved);
                            Some(moved)
                        } else {
                            None
                        }
                    });
                    if let (Some(moved), Some(width)) = (moved, dest_width) {
                        self.widths.insert(moved, width);
                    }
                }
            }
            Action::MoveColumnToIndex { index } => {
                if self.reject_move_index {
                    return Err("move rejected".to_string());
                }
                if let Some(focused) = self.focused
                    && let Some((ws, slot)) = self.find_column(focused)
                    && let Some(columns) = self.columns.get_mut(&ws)
                {
                    let column = columns.remove(slot);
                    let insert = index.saturating_sub(1).min(columns.len());
                    columns.insert(insert, column);
                }
                if let Some((a, b)) = self.swap_after_move_index.take() {
                    self.swap_columns(a, b);
                }
                if let Some((id, share)) = self.resize_on_move_index.take() {
                    self.apply_window_width(id, share);
                }
                return Ok(());
            }
            Action::MoveColumnToWorkspace {
                reference: WorkspaceReferenceArg::Id(target),
                ..
            } => {
                if let Some(focused) = self.focused
                    && let Some((ws, slot)) = self.find_column(focused)
                    && let Some(column) = self
                        .columns
                        .get_mut(&ws)
                        .and_then(|columns| (slot < columns.len()).then(|| columns.remove(slot)))
                {
                    for member in &column {
                        if let Some(meta) = self.windows.get_mut(member) {
                            meta.workspace = target;
                        }
                    }
                    self.columns.entry(target).or_default().push(column);
                }
            }
            Action::MoveWindowToWorkspace {
                window_id: Some(id),
                reference: WorkspaceReferenceArg::Id(target),
                ..
            } => {
                if let Some((ws, slot)) = self.find_column(id) {
                    if let Some(columns) = self.columns.get_mut(&ws) {
                        columns[slot].retain(|member| *member != id);
                        if columns[slot].is_empty() {
                            columns.remove(slot);
                        }
                    }
                    if let Some(meta) = self.windows.get_mut(&id) {
                        meta.workspace = target;
                    }
                    self.columns.entry(target).or_default().push(vec![id]);
                }
            }
            Action::ToggleWindowFloating { id: Some(id) } => {
                if let Some(ws_slot) = self.find_column(id)
                    && let Some(columns) = self.columns.get_mut(&ws_slot.0)
                {
                    columns[ws_slot.1].retain(|member| *member != id);
                    if columns[ws_slot.1].is_empty() {
                        columns.remove(ws_slot.1);
                    }
                }
                if let Some(meta) = self.windows.get_mut(&id) {
                    meta.floating = !meta.floating;
                    if !meta.floating {
                        let ws = meta.workspace;
                        self.columns.entry(ws).or_default().push(vec![id]);
                    }
                }
            }
            Action::SetWorkspaceName {
                name,
                workspace: Some(WorkspaceReferenceArg::Index(index)),
            } => {
                if let Some(ws) = self
                    .workspaces
                    .values_mut()
                    .find(|ws| ws.idx == index && ws.name.is_none())
                {
                    ws.name = Some(name);
                }
            }
            Action::Spawn { command }
                if command
                    .iter()
                    .any(|arg| arg.contains(super::plan::SCRATCHPAD_APP_ID)) =>
            {
                let ws = self
                    .workspaces
                    .values()
                    .find(|ws| ws.name.as_deref() == Some(super::plan::SCRATCHPAD_WORKSPACE))
                    .map(|ws| ws.id)
                    .unwrap_or(10);
                self.windows.insert(
                    999,
                    SimWindow {
                        title: "Ghostty".into(),
                        app_id: super::plan::SCRATCHPAD_APP_ID.into(),
                        workspace: ws,
                        floating: false,
                        urgent: false,
                    },
                );
                self.widths.insert(999, 1.0);
                self.columns.entry(ws).or_default().push(vec![999]);
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_output(&mut self, output: &str, action: &OutputAction) -> OutputConfigChanged {
        let Some(entry) = self.outputs.get_mut(output) else {
            return OutputConfigChanged::OutputWasMissing;
        };
        if let OutputAction::Mode {
            mode: ModeToSet::Specific(configured),
        } = action
        {
            let index = entry.modes.iter().position(|mode| {
                mode.width == configured.width
                    && mode.height == configured.height
                    && configured.refresh.is_none_or(|refresh| {
                        ((mode.refresh_rate as f64) / 1000.0 - refresh).abs() < 0.6
                    })
            });
            if let Some(index) = index {
                entry.current_mode = Some(index);
            }
        }
        OutputConfigChanged::Applied
    }
}

async fn start_layout_mock(
    model: LayoutModel,
) -> (
    TempDir,
    PathBuf,
    Arc<Mutex<LayoutModel>>,
    tokio::task::JoinHandle<()>,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("niri.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let shared = Arc::new(Mutex::new(model));
    let server_model = shared.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let model = server_model.clone();
            tokio::spawn(async move {
                handle_layout_connection(stream, model).await;
            });
        }
    });
    (dir, path, shared, handle)
}

async fn handle_layout_connection(stream: UnixStream, model: Arc<Mutex<LayoutModel>>) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    loop {
        let mut line = String::new();
        match tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => return,
            Ok(Ok(_)) => {}
        }
        let Ok(request) = serde_json::from_str::<Request>(line.trim()) else {
            continue;
        };
        let reply = {
            let mut model = model.lock().unwrap();
            match request {
                Request::Windows => {
                    model.advance_pending_widths();
                    if let Some((id, remaining)) = model.restore_focus_after_windows_reads {
                        if remaining <= 1 {
                            model.restore_focus_after_windows_reads = None;
                            model.focused = Some(id);
                        } else {
                            model.restore_focus_after_windows_reads = Some((id, remaining - 1));
                        }
                    }
                    let reply: Reply = Ok(Response::Windows(model.build_windows()));
                    serde_json::to_string(&reply).unwrap()
                }
                Request::Workspaces => {
                    let reply: Reply = Ok(Response::Workspaces(
                        model.workspaces.values().cloned().collect(),
                    ));
                    serde_json::to_string(&reply).unwrap()
                }
                Request::Outputs => {
                    let outputs: HashMap<String, Output> = model
                        .outputs
                        .iter()
                        .map(|(name, output)| (name.clone(), output.clone()))
                        .collect();
                    let reply: Reply = Ok(Response::Outputs(outputs));
                    serde_json::to_string(&reply).unwrap()
                }
                Request::Action(action) => match model.handle_action(action) {
                    Ok(()) => serde_json::json!({"Ok": "Handled"}).to_string(),
                    Err(message) => {
                        let reply: Reply = Err(message);
                        serde_json::to_string(&reply).unwrap()
                    }
                },
                Request::Output { output, action } => {
                    model.output_requests.push((output.clone(), action.clone()));
                    let changed = model.apply_output(&output, &action);
                    let reply: Reply = Ok(Response::OutputConfigChanged(changed));
                    serde_json::to_string(&reply).unwrap()
                }
                _ => serde_json::json!({"Ok": "Handled"}).to_string(),
            }
        };
        if write_half
            .write_all((reply + "\n").as_bytes())
            .await
            .is_err()
        {
            return;
        }
    }
}

fn state_for(model: &LayoutModel) -> NiriState {
    let mut state = NiriState::default();
    state.apply_outputs(
        model
            .outputs
            .iter()
            .map(|(name, output)| (name.clone(), output.clone()))
            .collect(),
    );
    state.apply_event(Event::WorkspacesChanged {
        workspaces: model.workspaces.values().cloned().collect(),
    });
    state.apply_event(Event::WindowsChanged {
        windows: model.build_windows(),
    });
    state
}

fn sync_windows(state: &mut NiriState, model: &LayoutModel) {
    state.apply_event(Event::WindowsChanged {
        windows: model.build_windows(),
    });
}

fn action_json(actions: &[Action]) -> Vec<serde_json::Value> {
    actions
        .iter()
        .map(|action| serde_json::to_value(action).unwrap())
        .collect()
}

#[tokio::test]
async fn simple_commands_execute_explicit_niri_actions() {
    let mut windows = vec![
        window(1, "Editor", 10, 1, 1),
        window(42, "Target", 10, 2, 1),
        window(7, "Seven", 10, 3, 1),
        window(9, "Nine", 10, 4, 1),
    ];
    windows[0].is_focused = true;
    let options = MockOptions {
        windows,
        ..Default::default()
    };
    let (_dir, path, mock, server) = start_mock(options).await;
    let mut state = NiriState::default();
    let pairs = [
        ("focus", "42"),
        ("close", "42"),
        ("maximize", "42"),
        ("float", "42"),
        ("center", "42"),
        ("overview", ""),
        ("screenshot-ui", ""),
        ("screenshot-screen", ""),
        ("screenshot-window", "7"),
        ("screenshot-window", ""),
        ("reload-config", ""),
        ("cast-window", "9"),
        ("cast-window", ""),
        ("cast-output", "eDP-1"),
        ("cast-output", ""),
        ("clear-cast", ""),
        ("stop-cast", "123"),
        ("workspace", "10"),
        ("set-urgent", "42"),
        ("unset-urgent", "42"),
    ];
    for (verb, target) in pairs {
        exec::handle_command(&path, &mut state, desktop_cmd(verb, target)).await;
    }
    // Invalid targets and other services must not reach Niri.
    exec::handle_command(&path, &mut state, desktop_cmd("focus", "abc")).await;
    exec::handle_command(
        &path,
        &mut state,
        crate::model::Command::new(Service::Network, "focus", "42"),
    )
    .await;

    let expected = vec![
        Action::FocusWindow { id: 42 },
        Action::CloseWindow { id: Some(42) },
        Action::MaximizeWindowToEdges { id: Some(42) },
        Action::ToggleWindowFloating { id: Some(42) },
        Action::CenterWindow { id: Some(42) },
        Action::ToggleOverview {},
        Action::Screenshot {
            show_pointer: true,
            path: None,
        },
        Action::ScreenshotScreen {
            write_to_disk: true,
            show_pointer: true,
            path: None,
        },
        Action::ScreenshotWindow {
            id: Some(7),
            write_to_disk: true,
            show_pointer: false,
            path: None,
        },
        Action::ScreenshotWindow {
            id: None,
            write_to_disk: true,
            show_pointer: false,
            path: None,
        },
        Action::LoadConfigFile { path: None },
        Action::SetDynamicCastWindow { id: Some(9) },
        Action::SetDynamicCastWindow { id: None },
        Action::SetDynamicCastMonitor {
            output: Some("eDP-1".into()),
        },
        Action::SetDynamicCastMonitor { output: None },
        Action::ClearDynamicCastTarget {},
        Action::StopCast { session_id: 123 },
        Action::FocusWorkspace {
            reference: WorkspaceReferenceArg::Id(10),
        },
        Action::SetWindowUrgent { id: 42 },
        Action::UnsetWindowUrgent { id: 42 },
    ];
    assert_eq!(action_json(&mock.actions()), action_json(&expected));

    // Unavailable windows are rejected for CLI untagged commands (epoch 0) and
    // stale stream epochs are rejected even when the window exists.
    let before = mock.actions().len();
    for verb in ["focus", "close", "maximize", "float", "center"] {
        exec::handle_command(&path, &mut state, desktop_cmd(verb, "999")).await;
    }
    exec::handle_command(&path, &mut state, desktop_cmd("screenshot-window", "999")).await;
    state.epoch = 2;
    let mut stale = desktop_cmd("close", "42");
    stale.epoch = 1;
    exec::handle_command(&path, &mut state, stale).await;
    assert_eq!(mock.actions().len(), before);

    // Untagged CLI commands still work on an available window at a nonzero epoch.
    exec::handle_command(&path, &mut state, desktop_cmd("focus", "42")).await;
    assert_eq!(mock.actions().len(), before + 1);
    assert_eq!(
        action_json(&mock.actions()[before..]),
        vec![serde_json::to_value(Action::FocusWindow { id: 42 }).unwrap()]
    );
    server.abort();
}

#[tokio::test]
async fn split_arbitrary_ids_keeps_focus_and_undo_restores_order_widths_and_focus() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());

    exec::handle_command(&path, &mut state, desktop_cmd("split", "4")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![4], vec![2], vec![3]]);
        assert_eq!(model.focused, Some(1));
        assert!((model.widths[&1] - 0.5).abs() < 1e-9);
        assert!((model.widths[&4] - 0.5).abs() < 1e-9);
        assert!((model.widths[&2] - 1.0).abs() < 1e-9);
        sync_windows(&mut state, &model);
    }
    assert!(state.undo.is_some());
    assert!(state.undo_valid());

    shared.lock().unwrap().clear_actions();
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3], vec![4]]);
        assert_eq!(model.focused, Some(1));
        assert!((model.widths[&1] - 1.0).abs() < 1e-9);
        assert!((model.widths[&2] - 1.0).abs() < 1e-9);
        assert!((model.widths[&3] - 1.0).abs() < 1e-9);
        assert!((model.widths[&4] - 1.0).abs() < 1e-9);
        let mut width_ids = Vec::new();
        for action in &model.actions {
            match action {
                Action::SetWindowWidth {
                    id: Some(id),
                    change: SizeChange::SetProportion(percent),
                } => {
                    assert!((percent - 100.0).abs() < 1e-9);
                    width_ids.push(*id);
                }
                Action::SetColumnWidth { .. } => {
                    panic!("undo must not use focus-relative SetColumnWidth")
                }
                _ => {}
            }
        }
        width_ids.sort_unstable();
        assert_eq!(width_ids, vec![1, 4]);
        let move_indices: Vec<usize> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::MoveColumnToIndex { index } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(
            move_indices,
            vec![4],
            "undo should move only the moved column"
        );
    }
    assert!(state.undo.is_none());
    server.abort();
}

#[tokio::test]
async fn split_neighbor_commands_and_invalid_targets() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(Some(2));
    model.add_output(output_named("HDMI-A-1", 1000, 1920));
    model.add_workspace(workspace(20, 1, "HDMI-A-1", false));
    model.set_columns(20, vec![vec![9]]);
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());

    // Partner on another workspace is rejected without any action.
    let before = shared.lock().unwrap().actions.len();
    exec::handle_command(&path, &mut state, desktop_cmd("split", "9")).await;
    assert_eq!(shared.lock().unwrap().actions.len(), before);

    exec::handle_command(&path, &mut state, desktop_cmd("split-next", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3]]);
        assert_eq!(model.focused, Some(2));
        assert!((model.widths[&2] - 0.5).abs() < 1e-9);
        assert!((model.widths[&3] - 0.5).abs() < 1e-9);
        sync_windows(&mut state, &model);
    }
    // Focused last window has no next pair; no actions are emitted.
    shared.lock().unwrap().set_focus(Some(3));
    let before = shared.lock().unwrap().actions.len();
    exec::handle_command(&path, &mut state, desktop_cmd("split-next", "")).await;
    assert_eq!(shared.lock().unwrap().actions.len(), before);

    shared.lock().unwrap().set_focus(Some(2));
    exec::handle_command(&path, &mut state, desktop_cmd("split-previous", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.focused, Some(2));
        assert!((model.widths[&1] - 0.5).abs() < 1e-9);
        assert!((model.widths[&2] - 0.5).abs() < 1e-9);
    }
    server.abort();
}

#[tokio::test]
async fn cycle_width_steps_and_restores_focus_for_non_focused_target() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2]]);
    model.set_focus(Some(2));
    model.set_width(1, 0.8);
    model.set_width(2, 0.3);
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());

    exec::handle_command(&path, &mut state, desktop_cmd("cycle", "1")).await;
    {
        let model = shared.lock().unwrap();
        assert!((model.widths[&1] - 0.5).abs() < 1e-9);
        assert_eq!(model.focused, Some(2));
        let actions = action_json(&model.actions);
        assert_eq!(
            actions,
            vec![
                serde_json::to_value(Action::SetWindowWidth {
                    id: Some(1),
                    change: SizeChange::SetProportion(50.0)
                })
                .unwrap()
            ]
        );
    }

    // Empty target acts on the focused window for CLI use.
    exec::handle_command(&path, &mut state, desktop_cmd("cycle", "")).await;
    {
        let model = shared.lock().unwrap();
        assert!((model.widths[&2] - 1.0).abs() < 1e-9);
        assert_eq!(model.focused, Some(2));
        let actions = action_json(&model.actions);
        assert_eq!(
            actions.last().unwrap(),
            &serde_json::to_value(Action::MaximizeWindowToEdges { id: Some(2) }).unwrap()
        );
        assert!(!actions.iter().any(|action| {
            action
                .get("FocusWindow")
                .and_then(|value| value.get("id"))
                .is_some()
        }));
    }

    // 0.5 share steps to a third.
    shared.lock().unwrap().set_width(1, 0.5);
    if let Some(ghostty) = shared.lock().unwrap().windows.get_mut(&1) {
        ghostty.floating = false;
    }
    exec::handle_command(&path, &mut state, desktop_cmd("cycle", "1")).await;
    {
        let model = shared.lock().unwrap();
        assert!((model.widths[&1] - 0.33333).abs() < 1e-4);
        assert_eq!(model.focused, Some(2));
    }
    server.abort();
}

#[tokio::test]
async fn menu_size_steps_target_the_column_or_row_without_focusing() {
    let mut model = LayoutModel::new();
    model.gap = 16.0;
    model.set_columns(10, vec![vec![1], vec![2, 3]]);
    model.set_focus(Some(1));
    model.set_width(2, 0.5);
    model.add_named_window(7, "Float");
    model.windows.get_mut(&7).unwrap().floating = true;
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    state.bar_height = 80;
    state.epoch = 4;
    for (verb, target, value, epoch) in [
        ("width-step", "2", -5, 4),
        ("height-step", "3", -5, 4),
        ("width-step", "2", -10, 4),
        ("width-step", "1", 5, 4),
        ("height-step", "7", -5, 4),
        ("width-step", "2", -5, 3),
        ("height-step", "91", -5, 4),
    ] {
        let mut command = desktop_cmd(verb, target);
        command.epoch = epoch;
        command.value = value;
        exec::handle_command(&path, &mut state, command).await;
    }
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.focused, Some(1));
        assert_eq!(model.widths[&2], 0.45);
        assert_eq!(model.widths[&3], 0.45);
        assert!(matches!(
            model.actions.as_slice(),
            [
                Action::SetWindowWidth {
                    id: Some(2),
                    change: SizeChange::SetFixed(450)
                },
                Action::SetWindowHeight {
                    id: Some(3),
                    change: SizeChange::SetFixed(950)
                }
            ]
        ));
    }
    // Use fresh geometry for each step, including non-multiples of five.
    for (initial, delta, expected) in [(0.08, -5, 0.05), (0.99, 5, 1.0)] {
        shared.lock().unwrap().set_width(2, initial);
        let mut command = desktop_cmd("width-step", "2");
        command.value = delta;
        exec::handle_command(&path, &mut state, command.clone()).await;
        exec::handle_command(&path, &mut state, command).await;
        assert_eq!(shared.lock().unwrap().widths[&2], expected);
    }
    assert_eq!(shared.lock().unwrap().actions.len(), 4);
    // Repeated clicks near the limit must not overrun it or lose the
    // second step while the client is still applying the first.
    {
        let mut model = shared.lock().unwrap();
        model.delay_width_apply_reads = 2;
        model.set_width(2, 0.90);
    }
    for _ in 0..3 {
        let mut command = desktop_cmd("width-step", "2");
        command.value = 5;
        exec::handle_command(&path, &mut state, command).await;
    }
    let mut model = shared.lock().unwrap();
    model.advance_pending_widths();
    assert_eq!(model.widths[&2], 1.0);
    assert_eq!(model.actions.len(), 6);
    assert!(model.pending_widths.is_empty());
    server.abort();
}

#[tokio::test]
async fn delayed_menu_steps_accumulate_reverse_and_expire_without_blocking_focus() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2]]);
    model.set_focus(Some(1));
    model.set_width(2, 0.5);
    model.delay_width_apply_reads = 8;
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let step = |value| {
        let mut command = desktop_cmd("width-step", "2");
        command.value = value;
        command
    };
    for value in [5, 5, -5, -5] {
        exec::handle_command(&path, &mut state, step(value)).await;
    }
    {
        let mut model = shared.lock().unwrap();
        let requested: Vec<_> = model
            .pending_widths
            .iter()
            .map(|&(_, width, _)| width)
            .collect();
        assert_eq!(requested, [0.55, 0.60, 0.55, 0.50]);
        assert_eq!(model.widths[&2], 0.50);
        model.pending_widths.clear();
        model.delay_width_apply_reads = 1000;
    }
    exec::handle_command(&path, &mut state, step(5)).await;
    state.resize_steps[0].as_mut().unwrap().last_step -= Duration::from_secs(1);
    exec::handle_command(&path, &mut state, step(5)).await;
    state.epoch += 1;
    exec::handle_command(&path, &mut state, step(5)).await;
    {
        let mut model = shared.lock().unwrap();
        assert!(
            model
                .pending_widths
                .iter()
                .all(|&(_, width, _)| width == 0.55)
        );
        model.pending_widths.clear();
        model.set_width(2, 0.8);
    }
    // The fresh 80% is external. A client ignoring all requests cannot
    // cause more than four writes, and the next Focus runs immediately.
    for _ in 0..32 {
        exec::handle_command(&path, &mut state, step(5)).await;
    }
    exec::handle_command(&path, &mut state, desktop_cmd("focus", "2")).await;
    let model = shared.lock().unwrap();
    let requested: Vec<_> = model
        .pending_widths
        .iter()
        .map(|&(_, width, _)| width)
        .collect();
    assert_eq!(requested, [0.85, 0.90, 0.95, 1.0]);
    assert_eq!(model.focused, Some(2));
    server.abort();
}

#[tokio::test]
async fn floating_window_cycle_is_disabled() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2]]);
    model.add_named_window(7, "Float");
    model.windows.get_mut(&7).unwrap().floating = true;
    model.set_focus(Some(1));
    model.set_width(7, 0.8);
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let before = shared.lock().unwrap().actions.len();
    exec::handle_command(&path, &mut state, desktop_cmd("cycle", "7")).await;
    assert_eq!(shared.lock().unwrap().actions.len(), before);
    assert_eq!(shared.lock().unwrap().focused, Some(1));
    server.abort();
}

#[tokio::test]
async fn move_before_after_preserves_stacked_siblings_and_supports_undo() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1, 5], vec![2], vec![3]]);
    model.set_focus(Some(2));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());

    exec::handle_command(&path, &mut state, desktop_cmd("move-after", "1,2")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![2], vec![1, 5], vec![3]]);
        assert_eq!(model.focused, Some(2));
        sync_windows(&mut state, &model);
    }
    assert!(
        state
            .undo
            .as_ref()
            .is_some_and(|record| record.kind == state::UndoKind::Move)
    );

    shared.lock().unwrap().clear_actions();
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1, 5], vec![2], vec![3]]);
        assert_eq!(model.focused, Some(2));
        assert!(
            !model.actions.iter().any(|action| matches!(
                action,
                Action::SetWindowWidth { .. } | Action::SetColumnWidth { .. }
            )),
            "move-only undo must not resize columns"
        );
        let move_indices: Vec<usize> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::MoveColumnToIndex { index } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(
            move_indices,
            vec![1],
            "undo should move only the moved column"
        );
    }

    exec::handle_command(&path, &mut state, desktop_cmd("move-before", "3,2")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1, 5], vec![3], vec![2]]);
        assert_eq!(model.focused, Some(2));
    }
    server.abort();
}

#[tokio::test]
async fn cross_output_column_move_places_source_relative_to_destination() {
    let mut model = LayoutModel::new();
    model.add_output(output_named("HDMI-A-1", 1000, 1920));
    model.add_workspace(workspace(20, 1, "HDMI-A-1", true));
    model.set_columns(10, vec![vec![1], vec![2]]);
    model.set_columns(20, vec![vec![3], vec![4]]);
    model.set_focus(Some(2));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());

    exec::handle_command(&path, &mut state, desktop_cmd("move-before", "1,4")).await;
    let model = shared.lock().unwrap();
    assert_eq!(model.columns[&10], vec![vec![2]]);
    assert_eq!(model.columns[&20], vec![vec![3], vec![1], vec![4]]);
    assert_eq!(model.focused, Some(2));
    let actions = action_json(&model.actions);
    assert!(
        actions.contains(
            &serde_json::to_value(Action::MoveColumnToWorkspace {
                reference: WorkspaceReferenceArg::Id(20),
                focus: false,
            })
            .unwrap()
        )
    );
    server.abort();
}

#[tokio::test]
async fn stack_merges_source_column_into_destination_column() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1, 5], vec![2]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());

    exec::handle_command(&path, &mut state, desktop_cmd("stack", "1,2")).await;
    let model = shared.lock().unwrap();
    assert_eq!(model.columns[&10], vec![vec![2, 1, 5]]);
    assert_eq!(model.focused, Some(1));
    server.abort();
}

#[tokio::test]
async fn detach_expels_stacked_window_and_tab_restores_focus() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1, 2], vec![3]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());

    exec::handle_command(&path, &mut state, desktop_cmd("detach", "2")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3]]);
        assert_eq!(model.focused, Some(1));
    }
    shared.lock().unwrap().clear_actions();
    exec::handle_command(&path, &mut state, desktop_cmd("tab", "3")).await;
    let model = shared.lock().unwrap();
    assert_eq!(model.focused, Some(1));
    let actions = action_json(&model.actions);
    assert_eq!(
        actions,
        vec![
            serde_json::to_value(Action::FocusWindow { id: 3 }).unwrap(),
            serde_json::to_value(Action::ToggleColumnTabbedDisplay {}).unwrap(),
            serde_json::to_value(Action::FocusWindow { id: 1 }).unwrap(),
        ]
    );
    server.abort();
}

#[tokio::test]
async fn refresh_rate_cycles_at_current_resolution_and_sets_specific_rate() {
    let model = LayoutModel::new();
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    assert_eq!(state.outputs["eDP-1"].current_mode, Some(0));

    exec::handle_command(&path, &mut state, desktop_cmd("rate", "eDP-1")).await;
    assert_eq!(state.outputs["eDP-1"].current_mode, Some(1));
    assert_eq!(
        shared.lock().unwrap().outputs["eDP-1"].current_mode,
        Some(1)
    );
    assert_eq!(shared.lock().unwrap().output_requests.len(), 1);
    {
        let requests = &shared.lock().unwrap().output_requests;
        assert_eq!(requests[0].0, "eDP-1");
        match &requests[0].1 {
            OutputAction::Mode {
                mode: ModeToSet::Specific(configured),
            } => {
                assert_eq!((configured.width, configured.height), (1920, 1080));
                assert_eq!(configured.refresh, Some(120.0));
            }
            other => panic!("unexpected output request {other:?}"),
        }
    }

    exec::handle_command(&path, &mut state, desktop_cmd("rate", "eDP-1")).await;
    assert_eq!(state.outputs["eDP-1"].current_mode, Some(0));
    assert_eq!(shared.lock().unwrap().output_requests.len(), 2);

    exec::handle_command(&path, &mut state, desktop_cmd("set-rate", "eDP-1,120000")).await;
    assert_eq!(state.outputs["eDP-1"].current_mode, Some(1));
    assert_eq!(shared.lock().unwrap().output_requests.len(), 3);
    assert!(matches!(
        &shared.lock().unwrap().output_requests[2].1,
        OutputAction::Mode {
            mode: ModeToSet::Specific(configured)
        } if configured.refresh == Some(120.0)
    ));

    // Unsupported rate at current resolution is ignored.
    shared.lock().unwrap().clear_actions();
    let requests_before = shared.lock().unwrap().output_requests.len();
    exec::handle_command(&path, &mut state, desktop_cmd("set-rate", "eDP-1,90000")).await;
    assert!(shared.lock().unwrap().actions.is_empty());
    assert_eq!(
        shared.lock().unwrap().output_requests.len(),
        requests_before
    );

    // outputs/resume genuinely refresh a differing cached mode.
    assert_eq!(state.outputs["eDP-1"].current_mode, Some(1));
    shared
        .lock()
        .unwrap()
        .outputs
        .get_mut("eDP-1")
        .unwrap()
        .current_mode = Some(0);
    exec::handle_command(&path, &mut state, desktop_cmd("outputs", "")).await;
    assert_eq!(state.outputs["eDP-1"].current_mode, Some(0));
    assert_eq!(
        shared.lock().unwrap().outputs["eDP-1"].current_mode,
        Some(0)
    );

    shared
        .lock()
        .unwrap()
        .outputs
        .get_mut("eDP-1")
        .unwrap()
        .current_mode = Some(1);
    exec::handle_command(&path, &mut state, desktop_cmd("resume", "")).await;
    assert_eq!(state.outputs["eDP-1"].current_mode, Some(1));
    server.abort();
}

#[tokio::test]
async fn power_rate_buttons_target_exact_fractional_modes_and_reject_stale_or_missing() {
    let mut model = LayoutModel::new();
    {
        let edp = model.outputs.get_mut("eDP-1").unwrap();
        edp.modes = vec![
            Mode {
                width: 1920,
                height: 1080,
                refresh_rate: 59940,
                is_preferred: true,
            },
            Mode {
                width: 1920,
                height: 1080,
                refresh_rate: 119880,
                is_preferred: false,
            },
            Mode {
                width: 1280,
                height: 720,
                refresh_rate: 90000,
                is_preferred: false,
            },
        ];
        edp.current_mode = Some(0);
    }
    let mut hdmi = output_named("HDMI-A-1", 1000, 1920);
    hdmi.modes = vec![
        Mode {
            width: 2560,
            height: 1440,
            refresh_rate: 59940,
            is_preferred: true,
        },
        Mode {
            width: 2560,
            height: 1440,
            refresh_rate: 119880,
            is_preferred: false,
        },
        Mode {
            width: 1920,
            height: 1080,
            refresh_rate: 60000,
            is_preferred: false,
        },
    ];
    hdmi.current_mode = Some(1);
    model.add_output(hdmi);
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    state.epoch = 9;
    let view = super::view::build_view_for_panel(&state, &[], None);
    assert!(view.items.is_empty());
    let edp = view.screens.iter().find(|s| s.name == "eDP-1").unwrap();
    assert_eq!(
        edp.rates
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        vec!["60 Hz", "120 Hz"]
    );
    let hdmi = view.screens.iter().find(|s| s.name == "HDMI-A-1").unwrap();
    assert_eq!(
        hdmi.rates
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        vec!["60 Hz", "120 Hz"]
    );
    assert_eq!(edp.rates[0].background, Some(0x63e1a2));
    assert_eq!(hdmi.rates[1].background, Some(0x63e1a2));

    // Exact fractional refresh target includes the connector and stream epoch.
    let choose_120 = match &edp.rates[1].left {
        crate::model::Action::Send(command) => command.clone(),
        _ => panic!("rate button command"),
    };
    assert_eq!(choose_120.service, Service::Desktop);
    assert_eq!(choose_120.verb, "set-rate");
    assert_eq!(choose_120.target, "eDP-1,119880");
    assert_eq!(choose_120.epoch, 9);
    exec::handle_command(&path, &mut state, choose_120).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.output_requests.len(), 1);
        assert_eq!(model.output_requests[0].0, "eDP-1");
        match &model.output_requests[0].1 {
            OutputAction::Mode {
                mode: ModeToSet::Specific(configured),
            } => {
                assert_eq!((configured.width, configured.height), (1920, 1080));
                assert!((configured.refresh.unwrap() - 119.88).abs() < 1e-9);
            }
            other => panic!("unexpected output request {other:?}"),
        }
        assert_eq!(model.outputs["eDP-1"].current_mode, Some(1));
    }

    // The other output keeps its own exact rate choices and connector target.
    let choose_hdmi_60 = match &hdmi.rates[0].left {
        crate::model::Action::Send(command) => command.clone(),
        _ => panic!("rate button command"),
    };
    assert_eq!(choose_hdmi_60.target, "HDMI-A-1,59940");
    assert_eq!(choose_hdmi_60.epoch, 9);
    exec::handle_command(&path, &mut state, choose_hdmi_60.clone()).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.output_requests.len(), 2);
        assert_eq!(model.output_requests[1].0, "HDMI-A-1");
        match &model.output_requests[1].1 {
            OutputAction::Mode {
                mode: ModeToSet::Specific(configured),
            } => {
                assert_eq!((configured.width, configured.height), (2560, 1440));
                assert!((configured.refresh.unwrap() - 59.94).abs() < 1e-9);
            }
            other => panic!("unexpected output request {other:?}"),
        }
        assert_eq!(model.outputs["HDMI-A-1"].current_mode, Some(0));
    }

    // Missing mode or connector are rejected safely against fresh outputs.
    shared
        .lock()
        .unwrap()
        .outputs
        .get_mut("HDMI-A-1")
        .unwrap()
        .modes
        .retain(|mode| mode.refresh_rate != 59940);
    let requests_before = shared.lock().unwrap().output_requests.len();
    exec::handle_command(&path, &mut state, choose_hdmi_60.clone()).await;
    assert_eq!(
        shared.lock().unwrap().output_requests.len(),
        requests_before,
        "removed mode must not be sent"
    );
    exec::handle_command(&path, &mut state, desktop_cmd("set-rate", "DP-9,60000")).await;
    exec::handle_command(&path, &mut state, desktop_cmd("set-rate", "eDP-1")).await;
    exec::handle_command(&path, &mut state, desktop_cmd("set-rate", "eDP-1,bad")).await;
    assert_eq!(
        shared.lock().unwrap().output_requests.len(),
        requests_before
    );

    // Stale epoch commands from a previous compositor stream are ignored.
    let mut stale = desktop_cmd("set-rate", "eDP-1,119880");
    stale.epoch = 9;
    state.epoch = 10;
    exec::handle_command(&path, &mut state, stale).await;
    assert_eq!(
        shared.lock().unwrap().output_requests.len(),
        requests_before
    );
    server.abort();
}

#[tokio::test]
async fn full_width_split_pins_the_viewport_and_scopes_undo_to_the_pair() {
    use crate::model::{Action as UiAction, Row};
    for conflict in [false, true] {
        let mut model = LayoutModel::new();
        model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
        model.set_focus(Some(2));
        model.steal_focus_on_set_width = conflict.then_some(1);
        let (_dir, path, shared, server) = start_layout_mock(model).await;
        let mut state = state_for(&shared.lock().unwrap());
        let mut command = desktop_cmd("split-right", "3");
        command.input = "2".into();
        exec::handle_command(&path, &mut state, command).await;
        {
            let model = shared.lock().unwrap();
            assert!(matches!(
                model.actions.first(),
                Some(Action::SetWindowWidth {
                    id: Some(2),
                    change: SizeChange::SetFixed(1000)
                })
            ));
            if conflict {
                assert_eq!(model.focused, Some(1));
                assert_eq!(model.actions.len(), 1);
                assert!(state.undo.is_none());
                server.abort();
                continue;
            }
            assert_eq!(model.focused, Some(2));
            assert!(matches!(
                &model.actions[1..],
                [
                    Action::SetWindowWidth {
                        id: Some(2),
                        change: SizeChange::SetFixed(500)
                    },
                    Action::SetWindowWidth {
                        id: Some(3),
                        change: SizeChange::SetFixed(500)
                    },
                ]
            ));
        }
        for id in ["1", "2", "3"] {
            let key = format!("window-{id}");
            let v = view::build_view_for_panel(&state, &[], Some(&key));
            let undo = v.panels[&key].rows.iter().find_map(|row| {
                let Row::Buttons(items) = row else {
                    return None;
                };
                items.iter().find_map(|item| match &item.left {
                    UiAction::Send(c) if c.verb == "undo" => Some(c.target.as_str()),
                    _ => None,
                })
            });
            assert_eq!(undo, (id != "1").then_some(id));
        }
        exec::handle_command(&path, &mut state, desktop_cmd("undo", "1")).await;
        assert!(state.undo_valid());
        exec::handle_command(&path, &mut state, desktop_cmd("undo", "2")).await;
        let model = shared.lock().unwrap();
        assert_eq!((model.widths[&2], model.widths[&3]), (1.0, 1.0));
        server.abort();
    }
}

#[tokio::test]
async fn glyph_split_uses_focused_width_and_places_partner_after_anchor_from_either_side() {
    for (anchor, partner, final_order) in [
        (1, 3, vec![vec![1], vec![3], vec![2]]),
        (3, 1, vec![vec![2], vec![3], vec![1]]),
        (2, 1, vec![vec![2], vec![1], vec![3]]),
    ] {
        let mut model = LayoutModel::new();
        let original = vec![vec![1], vec![2], vec![3]];
        model.set_columns(10, original.clone());
        model.set_focus(Some(anchor));
        model.set_width(anchor, 0.4);
        model.set_width(partner, 0.7);
        // Proportions account for Niri's inter-column gaps. Restoring a
        // raw client width as a fraction of output width would be too small.
        model.gap = 16.0;
        model.delay_width_apply_reads = 2;
        let (_dir, path, shared, server) = start_layout_mock(model).await;
        let mut state = state_for(&shared.lock().unwrap());
        let mut cmd = desktop_cmd("split-right", &partner.to_string());
        cmd.input = anchor.to_string();
        exec::handle_command(&path, &mut state, cmd).await;
        {
            let model = shared.lock().unwrap();
            assert_eq!(model.focused, Some(anchor));
            assert_eq!(model.columns[&10], final_order);
            assert_eq!(model.widths[&anchor], 0.2);
            assert_eq!(model.widths[&partner], 0.2);
            assert!(matches!(
                &model.actions[..],
                [
                    Action::FocusWindow { id: moved },
                    Action::MoveColumnToIndex { .. },
                    Action::FocusWindow { id: restored },
                    Action::SetWindowWidth { .. },
                    Action::SetWindowWidth { .. },
                ] if *moved == partner && *restored == anchor
            ));
            assert!(state.undo_valid());
        }
        exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], original);
        assert_eq!(model.focused, Some(anchor));
        assert_eq!(model.widths[&anchor], 0.4);
        assert_eq!(model.widths[&partner], 0.7);
        server.abort();
    }
}

#[tokio::test]
async fn glyph_split_waits_for_exact_nearby_client_widths_on_split_and_undo() {
    for partner in [2, 3] {
        let mut model = LayoutModel::new();
        model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
        model.set_focus(Some(1));
        model.set_width(1, 0.4);
        // 208 and 200 both fall within the legacy 1% screen tolerance.
        model.set_width(partner, 0.208);
        model.delay_width_apply_reads = 2;
        let (_dir, path, shared, server) = start_layout_mock(model).await;
        let mut state = state_for(&shared.lock().unwrap());
        let mut cmd = desktop_cmd("split-right", &partner.to_string());
        cmd.input = "1".into();
        exec::handle_command(&path, &mut state, cmd).await;
        {
            let model = shared.lock().unwrap();
            assert!(model.pending_widths.is_empty());
            assert_eq!(model.widths[&partner], 0.2);
            assert_eq!(state.windows[&partner].layout.window_size.0, 200);
            assert!(state.undo_valid());
            let mut stale = state.windows.clone();
            stale.get_mut(&partner).unwrap().layout.window_size.0 = 208;
            assert!(!state.undo_record_valid(state.undo.as_ref().unwrap(), &stale));
        }
        exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
        let model = shared.lock().unwrap();
        assert!(model.pending_widths.is_empty());
        assert_eq!(model.widths[&1], 0.4);
        assert_eq!(model.widths[&partner], 0.208);
        assert_eq!(state.windows[&partner].layout.window_size.0, 208);
        assert_eq!(model.focused, Some(1));
        server.abort();
    }
}

#[tokio::test]
async fn rejected_glyph_move_restores_anchor_without_resizing_or_consuming() {
    for verb in ["split-right", "split-below"] {
        let mut model = LayoutModel::new();
        model.set_columns(10, vec![vec![1], vec![2]]);
        model.set_focus(Some(2));
        model.reject_move_index = true;
        let (_dir, path, shared, server) = start_layout_mock(model).await;
        let mut state = state_for(&shared.lock().unwrap());
        let mut cmd = desktop_cmd(verb, "1");
        cmd.input = "2".into();
        exec::handle_command(&path, &mut state, cmd).await;
        let model = shared.lock().unwrap();
        assert_eq!(model.focused, Some(2));
        assert_eq!(model.columns[&10], vec![vec![1], vec![2]]);
        assert!(matches!(
            model.actions.as_slice(),
            [
                Action::FocusWindow { id: 1 },
                Action::MoveColumnToIndex { index: 2 },
                Action::FocusWindow { id: 2 },
            ]
        ));
        assert!(state.undo.is_none());
        server.abort();
    }
}

#[tokio::test]
async fn stacking_on_the_right_reveals_only_the_previous_split_peer() {
    for (partner, expected_focuses) in [
        (5, vec![5, 2, 3]), // From further right.
        (1, vec![1, 2, 3]), // From the other side of the pair.
        (4, vec![]),        // Already alongside the anchor.
        (2, vec![2, 3]),    // Consuming the left peer itself.
    ] {
        let mut model = LayoutModel::new();
        model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
        model.set_focus(Some(2));
        let (_dir, path, shared, server) = start_layout_mock(model).await;
        let mut state = state_for(&shared.lock().unwrap());
        let mut split = desktop_cmd("split-right", "3");
        split.input = "2".into();
        exec::handle_command(&path, &mut state, split).await;
        assert!(state.undo_valid());
        {
            let mut model = shared.lock().unwrap();
            // A new window outside the pair shouldn't invalidate it.
            model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4], vec![5]]);
            model.set_focus(Some(3));
            model.clear_actions();
            sync_windows(&mut state, &model);
        }
        let mut stack = desktop_cmd("split-below", &partner.to_string());
        stack.input = "3".into();
        exec::handle_command(&path, &mut state, stack).await;
        let model = shared.lock().unwrap();
        let focuses: Vec<_> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::FocusWindow { id } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(focuses, expected_focuses);
        assert_eq!(model.focused, Some(3));
        assert!(model.columns[&10].contains(&vec![3, partner]));
        assert_eq!(model.widths[&3], 0.5);
        assert_eq!(model.widths[&partner], 0.5);
        assert!(state.undo.is_none());
        server.abort();
    }
}

#[tokio::test]
async fn stacking_skips_the_old_peer_after_resize_or_reorder() {
    for resize in [false, true] {
        let mut model = LayoutModel::new();
        model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4], vec![5]]);
        model.set_focus(Some(2));
        let (_dir, path, shared, server) = start_layout_mock(model).await;
        let mut state = state_for(&shared.lock().unwrap());
        let mut split = desktop_cmd("split-right", "3");
        split.input = "2".into();
        exec::handle_command(&path, &mut state, split).await;
        assert_eq!(state.split_pair.unwrap().ids, [2, 3]);
        {
            let mut model = shared.lock().unwrap();
            if resize {
                model.set_width(2, 0.7);
            } else {
                model.swap_columns(1, 2);
            }
            model.set_focus(Some(3));
            model.clear_actions();
            sync_windows(&mut state, &model);
        }
        let mut stack = desktop_cmd("split-below", "5");
        stack.input = "3".into();
        exec::handle_command(&path, &mut state, stack).await;
        let model = shared.lock().unwrap();
        assert!(model.columns[&10].contains(&vec![3, 5]));
        assert_eq!(model.focused, Some(3));
        assert!(
            !model
                .actions
                .iter()
                .any(|a| matches!(a, Action::FocusWindow { id: 1 | 2 }))
        );
        server.abort();
    }
}

#[tokio::test]
async fn proportional_split_with_gaps_preserves_the_view_without_granting_undo() {
    let mut model = LayoutModel::new();
    model.gap = 16.0;
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(2));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    // The focused window is the right member of this proportional split.
    exec::handle_command(&path, &mut state, desktop_cmd("split", "1")).await;
    assert!(state.undo.is_none());
    let pair = state.split_pair.unwrap();
    assert_eq!(pair.ids, [1, 2]);
    assert_eq!(pair.widths, [476.0, 476.0]);
    shared.lock().unwrap().clear_actions();
    let mut stack = desktop_cmd("split-below", "4");
    stack.input = "2".into();
    exec::handle_command(&path, &mut state, stack).await;
    let model = shared.lock().unwrap();
    assert!(matches!(
        model.actions.as_slice(),
        [
            Action::FocusWindow { id: 4 },
            Action::MoveColumnToIndex { .. },
            Action::FocusWindow { id: 1 },
            Action::FocusWindow { id: 2 },
            ..
        ]
    ));
    assert_eq!(model.columns[&10], vec![vec![1], vec![2, 4], vec![3]]);
    assert!(state.undo.is_none());
    assert!(state.split_pair.is_none());
    server.abort();
}

#[tokio::test]
async fn stacking_rechecks_layout_and_focus_while_revealing_the_left_peer() {
    for reject in [true, false] {
        let mut model = LayoutModel::new();
        model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4], vec![5]]);
        model.set_focus(Some(2));
        let (_dir, path, shared, server) = start_layout_mock(model).await;
        let mut state = state_for(&shared.lock().unwrap());
        let mut split = desktop_cmd("split-right", "3");
        split.input = "2".into();
        exec::handle_command(&path, &mut state, split).await;
        {
            let mut model = shared.lock().unwrap();
            model.set_focus(Some(3));
            model.clear_actions();
            if reject {
                model.reject_focus_id = Some(2);
            } else {
                model.swap_on_focus = Some((2, 1, 4));
            }
            sync_windows(&mut state, &model);
        }
        let mut stack = desktop_cmd("split-below", "5");
        stack.input = "3".into();
        exec::handle_command(&path, &mut state, stack).await;
        let model = shared.lock().unwrap();
        assert_eq!(model.focused, Some(if reject { 3 } else { 2 }));
        assert!(model.columns[&10].iter().all(|col| col.len() == 1));
        assert!(model.actions.iter().all(|a| matches!(
            a,
            Action::FocusWindow { .. } | Action::MoveColumnToIndex { .. }
        )));
        assert!(state.undo.is_none());
        server.abort();
    }
}

#[tokio::test]
async fn glyph_below_preserves_width_and_rechecks_focus_before_consuming() {
    for (anchor, partner, final_order) in [
        (1, 3, vec![vec![1, 3], vec![2]]),
        (3, 1, vec![vec![2], vec![3, 1]]),
        (1, 2, vec![vec![1, 2], vec![3]]),
    ] {
        let mut model = LayoutModel::new();
        model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
        model.set_focus(Some(anchor));
        model.set_width(anchor, 0.4);
        let (_dir, path, shared, server) = start_layout_mock(model).await;
        let mut state = state_for(&shared.lock().unwrap());
        let mut cmd = desktop_cmd("split-below", &partner.to_string());
        cmd.input = anchor.to_string();
        exec::handle_command(&path, &mut state, cmd).await;
        let model = shared.lock().unwrap();
        assert_eq!(model.focused, Some(anchor));
        assert_eq!(model.columns[&10], final_order);
        assert_eq!(model.widths[&anchor], 0.4);
        assert_eq!(model.widths[&partner], 0.4);
        assert!(
            matches!(model.actions.as_slice(), [.., Action::SetColumnDisplay {display: niri_ipc::ColumnDisplay::Normal}, Action::ConsumeWindowIntoColumn {}, Action::SetWindowHeight {id: Some(id), change: SizeChange::SetProportion(50.0)}] if *id == anchor)
        );
        assert!(state.undo.is_none());
        server.abort();
    }

    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(Some(1));
    model.steal_focus_on_display = Some(3);
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    for verb in ["split-below", "split-right"] {
        for invalid in ["", "3"] {
            let mut cmd = desktop_cmd(verb, "2");
            cmd.input = invalid.into();
            exec::handle_command(&path, &mut state, cmd).await;
        }
    }
    assert!(shared.lock().unwrap().actions.is_empty());
    let mut cmd = desktop_cmd("split-below", "2");
    cmd.input = "1".into();
    exec::handle_command(&path, &mut state, cmd).await;
    let model = shared.lock().unwrap();
    assert_eq!(model.focused, Some(3));
    assert!(matches!(
        model.actions.as_slice(),
        [Action::SetColumnDisplay { .. }]
    ));
    server.abort();
}

#[tokio::test]
async fn split_reverse_nonadjacent_anchors_on_focused_window() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(4));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());

    // A B C D, D focused, A chosen -> B C A D per DESIGN.md split anchor.
    exec::handle_command(&path, &mut state, desktop_cmd("split", "1")).await;
    let model = shared.lock().unwrap();
    assert_eq!(model.columns[&10], vec![vec![2], vec![3], vec![1], vec![4]]);
    assert_eq!(model.focused, Some(4));
    assert!((model.widths[&1] - 0.5).abs() < 1e-9);
    assert!((model.widths[&4] - 0.5).abs() < 1e-9);
    assert!((model.widths[&2] - 1.0).abs() < 1e-9);
    assert!((model.widths[&3] - 1.0).abs() < 1e-9);
    server.abort();
}

#[tokio::test]
async fn focus_conflict_and_window_closure_abort_dependent_actions() {
    // Focus changed by another actor right after FocusWindow: abort without
    // move/width actions and without stealing focus back.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(Some(1));
    model.steal_focus_after_focus = Some(2);
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("move-after", "1,2")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3]]);
        assert_eq!(model.focused, Some(2));
        assert_eq!(
            action_json(&model.actions),
            vec![serde_json::to_value(Action::FocusWindow { id: 1 }).unwrap()]
        );
    }
    server.abort();

    // Tab uses a focus-relative action: conflict must skip the toggle too.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(Some(1));
    model.steal_focus_after_focus = Some(2);
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    exec::handle_command(&path, &mut state, desktop_cmd("tab", "3")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.focused, Some(2));
        assert_eq!(
            action_json(&model.actions),
            vec![serde_json::to_value(Action::FocusWindow { id: 3 }).unwrap()]
        );
    }
    server.abort();

    // Target window closes immediately after FocusWindow: closure is a
    // conflict; no move, resize, or focus restore may follow.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(Some(1));
    model.close_after_focus = true;
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("split", "3")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2]]);
        assert_eq!(model.focused, None);
        assert_eq!(
            action_json(&model.actions),
            vec![serde_json::to_value(Action::FocusWindow { id: 3 }).unwrap()]
        );
    }
    server.abort();
}

#[tokio::test]
async fn undo_stops_on_failed_focus_without_any_resize() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("split", "4")).await;
    assert!(state.undo.is_some());
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![4], vec![2], vec![3]]);
    }
    {
        let mut model = shared.lock().unwrap();
        model.clear_actions();
        model.reject_focus = true;
    }
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    let model = shared.lock().unwrap();
    assert_eq!(model.columns[&10], vec![vec![1], vec![4], vec![2], vec![3]]);
    assert!((model.widths[&1] - 0.5).abs() < 1e-9);
    assert!((model.widths[&4] - 0.5).abs() < 1e-9);
    assert!(
        !model.actions.iter().any(|action| matches!(
            action,
            Action::MoveColumnToIndex { .. }
                | Action::SetWindowWidth { .. }
                | Action::SetColumnWidth { .. }
        )),
        "failed focus must stop all undo mutations"
    );
    server.abort();
}

#[tokio::test]
async fn undo_stops_on_failed_move_without_any_resize() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("split", "4")).await;
    {
        let mut model = shared.lock().unwrap();
        model.clear_actions();
        model.reject_move_index = true;
    }
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    let model = shared.lock().unwrap();
    assert_eq!(model.columns[&10], vec![vec![1], vec![4], vec![2], vec![3]]);
    assert!((model.widths[&1] - 0.5).abs() < 1e-9);
    assert!((model.widths[&4] - 0.5).abs() < 1e-9);
    assert!(
        !model.actions.iter().any(|action| matches!(
            action,
            Action::SetWindowWidth { .. } | Action::SetColumnWidth { .. }
        )),
        "failed move must stop undo before width restoration"
    );
    server.abort();
}

#[tokio::test]
async fn stale_layout_commands_validate_against_fresh_windows() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    // The server layout changed without the cached event state knowing.
    {
        let mut model = shared.lock().unwrap();
        model.set_columns(10, vec![vec![1], vec![2]]);
        model.clear_actions();
    }
    for (verb, target) in [
        ("split", "4"),
        ("move-after", "1,4"),
        ("stack", "1,4"),
        ("tab", "4"),
        ("detach", "4"),
        ("cycle", "4"),
    ] {
        exec::handle_command(&path, &mut state, desktop_cmd(verb, target)).await;
    }
    assert!(shared.lock().unwrap().actions.is_empty());
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_drops_queued_commands_and_rejects_stale_epoch_with_id_reuse() {
    let old_events = vec![
        Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, "eDP-1", true)],
        },
        Event::WindowsChanged {
            windows: vec![window(1, "Old", 10, 1, 1)],
        },
        Event::OverviewOpenedOrClosed { is_open: false },
        Event::ConfigLoaded { failed: false },
        Event::CastsChanged { casts: vec![] },
    ];
    let new_events = vec![
        Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, "eDP-1", true)],
        },
        Event::WindowsChanged {
            windows: vec![window(1, "New", 10, 1, 1)],
        },
        Event::OverviewOpenedOrClosed { is_open: false },
        Event::ConfigLoaded { failed: false },
        Event::CastsChanged { casts: vec![] },
    ];
    let options = MockOptions {
        event_script: vec![
            EventSession {
                events: old_events,
                delay_ms: 0,
                close_after_ms: Some(120),
            },
            EventSession {
                events: new_events,
                delay_ms: 800,
                close_after_ms: None,
            },
        ],
        windows: vec![window(1, "New", 10, 1, 1)],
        ..Default::default()
    };
    let (_dir, path, mock, server) = start_mock(options).await;
    let (settings_tx, settings_rx) = tokio::sync::watch::channel(Settings::default());
    let (updates_tx, mut updates_rx) = tokio::sync::watch::channel(Default::default());
    let (commands_tx, commands_rx) = tokio::sync::mpsc::channel(16);
    let ctx = Context {
        settings: settings_rx,
        updates: updates_tx,
        commands: commands_rx,
    };
    let task = tokio::spawn(run_with_source(ctx, SocketSource::Fixed(path)));

    let old_view = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let snapshot = updates_rx.borrow_and_update().clone();
            if snapshot
                .screens
                .first()
                .and_then(|screen| screen.tasks.first())
                .is_some_and(|task| task.app_id == "Old")
            {
                return snapshot;
            }
            if updates_rx.changed().await.is_err() {
                panic!("updates channel closed");
            }
        }
    })
    .await
    .expect("old view not published");
    let old_epoch = old_view.screens[0].epoch;
    assert!(old_epoch > 0);

    // Wait for the first stream to drop and the second connection to be in
    // its pre-snapshot delay.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut stale = desktop_cmd("close", "1");
    stale.epoch = old_epoch;
    commands_tx.send(stale).await.unwrap();
    // CLI untagged command queued before fresh snapshots must also be dropped.
    commands_tx.send(desktop_cmd("close", "1")).await.unwrap();

    let new_view = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let snapshot = updates_rx.borrow_and_update().clone();
            if snapshot
                .screens
                .first()
                .and_then(|screen| screen.tasks.first())
                .is_some_and(|task| task.app_id == "New")
            {
                return snapshot;
            }
            if updates_rx.changed().await.is_err() {
                panic!("updates channel closed");
            }
        }
    })
    .await
    .expect("fresh view after reconnect not published");
    assert_eq!(new_view.screens[0].epoch, old_epoch + 1);

    // A stale epoch command arriving after the fresh snapshot is rejected even
    // though window ID 1 has been reused by the new window.
    let mut stale_after = desktop_cmd("close", "1");
    stale_after.epoch = old_epoch;
    commands_tx.send(stale_after).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        mock.actions().is_empty(),
        "stale or pre-snapshot close commands must not reach Niri: {:?}",
        action_json(&mock.actions())
    );
    assert_eq!(new_view.screens[0].tasks[0].id, 1);

    drop(commands_tx);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("run did not exit")
        .unwrap();
    drop(settings_tx);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coalesced_a_c_a_focus_burst_publishes_changed_revision_for_same_id() {
    let mut a = window(1, "Editor", 10, 1, 1);
    a.is_focused = true;
    let c = window(3, "Other", 10, 2, 1);
    let options = MockOptions {
        events: vec![
            Event::WorkspacesChanged {
                workspaces: vec![workspace(10, 1, "eDP-1", true)],
            },
            Event::WindowsChanged {
                windows: vec![a, c],
            },
            Event::OverviewOpenedOrClosed { is_open: false },
            Event::ConfigLoaded { failed: false },
            Event::CastsChanged { casts: vec![] },
            Event::WindowFocusChanged { id: Some(3) },
            Event::WindowFocusChanged { id: Some(1) },
        ],
        ..Default::default()
    };
    let (_dir, path, _mock, server) = start_mock(options).await;
    let (settings_tx, settings_rx) = tokio::sync::watch::channel(Settings::default());
    let (updates_tx, mut updates_rx) = tokio::sync::watch::channel(Default::default());
    let (commands_tx, commands_rx) = tokio::sync::mpsc::channel(1);
    let ctx = Context {
        settings: settings_rx,
        updates: updates_tx,
        commands: commands_rx,
    };
    let task = tokio::spawn(run_with_source(ctx, SocketSource::Fixed(path)));
    let view = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let snapshot = updates_rx.borrow_and_update().clone();
            if let Some(screen) = snapshot.screens.first()
                && screen.tasks.len() == 2
                && screen.global_focus == Some(1)
                && screen.focus_revision >= 3
                && screen.tasks.iter().any(|task| task.id == 1 && task.focused)
            {
                return snapshot;
            }
            if updates_rx.changed().await.is_err() {
                panic!("updates channel closed");
            }
        }
    })
    .await
    .expect("final coalesced view not published");
    assert!(
        view.screens[0]
            .tasks
            .iter()
            .any(|task| task.id == 1 && task.focused)
    );
    assert_eq!(view.screens[0].global_focus, Some(1));
    assert!(
        view.screens[0].focus_revision >= 3,
        "A->C->A must advance focus_revision even with same final ID"
    );
    drop(commands_tx);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    drop(settings_tx);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn layout_event_burst_coalesces_preserving_order() {
    let mut events = vec![
        Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, "eDP-1", true)],
        },
        Event::WindowsChanged {
            // The editor only sorts after this marker on the final event.
            windows: vec![
                window(1, "Editor", 10, 1, 1),
                window(2, "Marker", 10, 399, 1),
            ],
        },
        Event::OverviewOpenedOrClosed { is_open: false },
        Event::ConfigLoaded { failed: false },
        Event::CastsChanged { casts: vec![] },
    ];
    for column in 2..=400usize {
        events.push(Event::WindowLayoutsChanged {
            changes: vec![(
                1,
                WindowLayout {
                    pos_in_scrolling_layout: Some((column, 1)),
                    tile_size: (900.0, 1080.0),
                    window_size: (900, 1080),
                    tile_pos_in_workspace_view: None,
                    window_offset_in_tile: (0.0, 0.0),
                },
            )],
        });
    }
    let options = MockOptions {
        events,
        ..Default::default()
    };
    let (_dir, path, _mock, server) = start_mock(options).await;
    // Expose every intermediate column in the open menu. Task order alone
    // would let identical-view suppression hide an unbatched event loop.
    let (settings_tx, settings_rx) = tokio::sync::watch::channel(Settings {
        panel: Some("window-1".into()),
        ..Default::default()
    });
    let (updates_tx, mut updates_rx) = tokio::sync::watch::channel(Default::default());
    let (commands_tx, commands_rx) = tokio::sync::mpsc::channel(1);
    let ctx = Context {
        settings: settings_rx,
        updates: updates_tx,
        commands: commands_rx,
    };
    let task = tokio::spawn(run_with_source(ctx, SocketSource::Fixed(path)));
    let mut publications = 0usize;
    let final_view = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = updates_rx.borrow_and_update().clone();
            if snapshot
                .screens
                .first()
                .and_then(|screen| screen.tasks.first())
                .is_some_and(|task| task.id == 2)
            {
                return snapshot;
            }
            if updates_rx.changed().await.is_err() {
                panic!("updates channel closed");
            }
            publications += 1;
        }
    })
    .await
    .expect("final coalesced view not published");
    assert_eq!(final_view.screens[0].tasks.len(), 2);
    assert_eq!(final_view.screens[0].tasks[1].id, 1);
    assert!(final_view.panels["window-1"].rows.iter().any(|row| {
        matches!(row, crate::model::Row::Text(text) if text.contains("Column 400, tile 1"))
    }));
    assert!(
        publications < 200,
        "burst was not coalesced ({publications} intermediate publications)"
    );
    drop(commands_tx);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    drop(settings_tx);
    server.abort();
}

#[tokio::test]
async fn split_command_rejects_conflicting_captured_focus_and_accepts_cli_untagged() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());

    // Menu/pointer split captured original focus A=1, but focus moved to C=3
    // before the command ran: reject the stale gesture without any action.
    shared.lock().unwrap().set_focus(Some(3));
    let before = shared.lock().unwrap().actions.len();
    let mut stale_split = desktop_cmd("split", "2");
    stale_split.input = "1".to_string();
    exec::handle_command(&path, &mut state, stale_split).await;
    assert_eq!(shared.lock().unwrap().actions.len(), before);
    assert_eq!(
        shared.lock().unwrap().columns[&10],
        vec![vec![1], vec![2], vec![3]]
    );

    // Malformed nonempty input is also rejected.
    let mut malformed = desktop_cmd("split", "2");
    malformed.input = "not-an-id".to_string();
    exec::handle_command(&path, &mut state, malformed).await;
    assert_eq!(shared.lock().unwrap().actions.len(), before);

    // Matching captured focus is accepted.
    shared.lock().unwrap().set_focus(Some(1));
    let mut matched = desktop_cmd("split", "2");
    matched.input = "1".to_string();
    exec::handle_command(&path, &mut state, matched).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3]]);
        assert!((model.widths[&1] - 0.5).abs() < 1e-9);
        assert!((model.widths[&2] - 0.5).abs() < 1e-9);
        assert_eq!(model.focused, Some(1));
    }

    server.abort();

    // CLI untagged (empty input) uses the current focus at execution time.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(Some(3));
    let (_dir2, path, shared, server2) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("split", "2")).await;
    let model = shared.lock().unwrap();
    assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3]]);
    assert!((model.widths[&2] - 0.5).abs() < 1e-9);
    assert!((model.widths[&3] - 0.5).abs() < 1e-9);
    assert_eq!(model.focused, Some(3));
    server2.abort();
}

#[tokio::test]
async fn split_ui_gesture_rejects_stacked_targets_with_hidden_siblings() {
    // Focused window shares its column with a hidden sibling.
    let mut model = LayoutModel::new();
    model.add_named_window(99, "xwaylandvideobridge");
    model.set_columns(10, vec![vec![1, 99], vec![2]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    shared.lock().unwrap().clear_actions();
    let mut command = desktop_cmd("split", "2");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert!(model.actions.is_empty(), "stacked UI split must not act");
        assert_eq!(model.columns[&10], vec![vec![1, 99], vec![2]]);
    }
    server.abort();

    // Chosen window shares its column with a hidden sibling.
    let mut model = LayoutModel::new();
    model.add_named_window(98, "niri.f1.ghostty");
    model.set_columns(10, vec![vec![1], vec![2, 98]]);
    model.set_focus(Some(1));
    let (_dir2, path, shared, server2) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "2");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert!(
            model.actions.is_empty(),
            "stacked target must not be detached"
        );
        assert_eq!(model.columns[&10], vec![vec![1], vec![2, 98]]);
    }
    server2.abort();
}

#[tokio::test]
async fn split_revalidates_between_width_writes_and_ignores_conflicts() {
    // A closure after the first width write aborts before the second resize.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    model.close_after_set_width = Some(1);
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    shared.lock().unwrap().clear_actions();
    let mut command = desktop_cmd("split", "4");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        let widths: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(widths, vec![1]);
        assert!((model.widths.get(&4).copied().unwrap_or(1.0) - 1.0).abs() < 1e-9);
    }
    server.abort();

    // A focus conflict after the first width write aborts before the second resize.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    model.steal_focus_on_set_width = Some(2);
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "4");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        let widths: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(widths, vec![1]);
        assert_eq!(model.focused, Some(2));
        assert!((model.widths.get(&4).copied().unwrap_or(1.0) - 1.0).abs() < 1e-9);
    }
    server.abort();
}

#[tokio::test]
async fn split_undo_does_not_reverse_concurrent_resize_of_unrelated_window() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    model.resize_other_on_set_width = Some((2, 0.25));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "4");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let mut model = shared.lock().unwrap();
        assert!((model.widths[&1] - 0.5).abs() < 1e-9);
        assert!((model.widths[&4] - 0.5).abs() < 1e-9);
        assert!((model.widths[&2] - 0.25).abs() < 1e-9);
        sync_windows(&mut state, &model);
        model.clear_actions();
    }
    assert!(state.undo.is_some());
    assert!(state.undo_valid());
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert!((model.widths[&1] - 1.0).abs() < 1e-9);
        assert!((model.widths[&4] - 1.0).abs() < 1e-9);
        assert!(
            (model.widths[&2] - 0.25).abs() < 1e-9,
            "concurrent resize of unrelated window must not be undone"
        );
        for action in &model.actions {
            if let Action::SetWindowWidth { id: Some(id), .. } = action {
                assert!(*id == 1 || *id == 4, "unexpected width write for {id}");
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn menu_split_waits_bounded_for_restored_focus_and_aborts_conflicts() {
    // Layer focus is null; Niri restores original focus after two reads.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(None);
    model.restore_focus_after_windows_reads = Some((1, 2));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "2");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3]]);
        assert!((model.widths[&1] - 0.5).abs() < 1e-9);
        assert!((model.widths[&2] - 0.5).abs() < 1e-9);
        assert_eq!(model.focused, Some(1));
    }
    server.abort();

    // Focus restores to a different non-null window: abort immediately.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(None);
    model.restore_focus_after_windows_reads = Some((3, 2));
    let (_dir2, path, shared, server2) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    shared.lock().unwrap().clear_actions();
    let mut command = desktop_cmd("split", "2");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert!(model.actions.is_empty());
        assert_eq!(model.focused, Some(3));
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3]]);
    }
    server2.abort();

    // Focus never restores: bounded wait aborts without forced focus restore.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(None);
    let (_dir3, path, shared, server3) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "2");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert!(model.actions.is_empty());
        assert_eq!(model.focused, None);
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3]]);
    }
    server3.abort();
}

#[tokio::test]
async fn undo_remains_eligible_while_layer_focus_is_null_and_executes() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("split", "4")).await;
    {
        let model = shared.lock().unwrap();
        sync_windows(&mut state, &model);
    }
    state.apply_event(Event::WindowFocusChanged { id: None });
    state.workspaces.get_mut(&10).unwrap().active_window_id = Some(1);
    assert!(
        state.undo_valid(),
        "layer focus null must not drop undo eligibility"
    );
    let view = super::view::build_view_for_panel(&state, &[], Some("window-2"));
    assert_eq!(view.screens[0].global_focus, Some(1));
    shared.lock().unwrap().set_focus(None);
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    let model = shared.lock().unwrap();
    assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3], vec![4]]);
    assert!((model.widths[&1] - 1.0).abs() < 1e-9);
    assert!((model.widths[&4] - 1.0).abs() < 1e-9);
    server.abort();
}

#[tokio::test]
async fn delayed_width_apply_settles_before_after_snapshot_and_undo_verify() {
    // Forward split reproducing Editor 40%, Files 50%, Browser 60% on 1800px.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_width(1, 0.4);
    model.set_width(2, 0.5);
    model.set_width(3, 0.6);
    model.set_focus(Some(1));
    model.delay_width_apply_reads = 2;
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "3");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![3], vec![2]]);
        assert!((model.widths[&1] - 0.5).abs() < 1e-9);
        assert!((model.widths[&3] - 0.5).abs() < 1e-9);
        assert!((model.widths[&2] - 0.5).abs() < 1e-9);
        assert_eq!(model.focused, Some(1));
        sync_windows(&mut state, &model);
    }
    assert!(state.undo.is_some());
    assert!(
        state.undo_valid(),
        "after snapshot must carry settled 0.5 widths"
    );
    {
        let mut model = shared.lock().unwrap();
        model.set_focus(Some(2));
        model.clear_actions();
    }
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3]]);
        assert!((model.widths[&1] - 0.4).abs() < 1e-9);
        assert!((model.widths[&3] - 0.6).abs() < 1e-9);
        assert!((model.widths[&2] - 0.5).abs() < 1e-9);
        assert_eq!(model.focused, Some(1));
        let width_ids: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(width_ids, vec![1, 3]);
    }
    server.abort();

    // Reverse split: focused on the right, chosen on the left.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_width(1, 0.4);
    model.set_width(2, 0.5);
    model.set_width(3, 0.5);
    model.set_width(4, 0.6);
    model.set_focus(Some(4));
    model.delay_width_apply_reads = 2;
    let (_dir2, path, shared, server2) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "1");
    command.input = "4".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![2], vec![3], vec![1], vec![4]]);
        assert!((model.widths[&1] - 0.5).abs() < 1e-9);
        assert!((model.widths[&4] - 0.5).abs() < 1e-9);
        assert_eq!(model.focused, Some(4));
        sync_windows(&mut state, &model);
    }
    assert!(state.undo.is_some());
    assert!(state.undo_valid());
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3], vec![4]]);
        assert!((model.widths[&1] - 0.4).abs() < 1e-9);
        assert!((model.widths[&4] - 0.6).abs() < 1e-9);
        assert_eq!(model.focused, Some(4));
    }
    server2.abort();
}

#[tokio::test]
async fn concurrent_reorder_or_pending_width_resize_is_never_overwritten_or_undone() {
    // B/C swap after the split move read must reject recording undo.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    model.swap_after_move_index = Some((2, 3));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "4");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let mut model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![4], vec![3], vec![2]]);
        assert!(state.undo.is_none());
        assert!(model.actions.iter().all(|action| !matches!(
            action,
            Action::SetWindowWidth { .. } | Action::SetColumnWidth { .. }
        )));
        model.clear_actions();
    }
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    assert_eq!(
        shared.lock().unwrap().columns[&10],
        vec![vec![1], vec![4], vec![3], vec![2]]
    );
    assert!(shared.lock().unwrap().actions.is_empty());
    server.abort();

    // B/C swap during focus restoration is caught by the final guard.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    model.swap_on_focus = Some((1, 2, 3));
    let (_dir2, path, shared, server2) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "4");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let mut model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![4], vec![3], vec![2]]);
        assert!(state.undo.is_none());
        assert!((model.widths[&1] - 0.5).abs() < 1e-9);
        model.clear_actions();
    }
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![4], vec![3], vec![2]]);
        assert!(model.actions.is_empty());
    }
    server2.abort();

    // Move drag rejected when unexpected reorder happens after the move.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(2));
    model.swap_after_move_index = Some((2, 3));
    let (_dir3, path, shared, server3) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("move-after", "1,2")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![3], vec![1], vec![2], vec![4]]);
        assert!(state.undo.is_none());
    }
    server3.abort();

    // Concurrent resize of the not-yet-written chosen window aborts split.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(Some(1));
    model.resize_other_on_set_width = Some((3, 0.7));
    let (_dir4, path, shared, server4) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "3");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert!((model.widths[&3] - 0.7).abs() < 1e-9);
        assert!(state.undo.is_none());
        let width_ids: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(width_ids, vec![1]);
    }
    server4.abort();

    // Concurrent resize of the not-yet-written undo target aborts before it.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    let (_dir5, path, shared, server5) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("split", "4")).await;
    {
        let mut model = shared.lock().unwrap();
        sync_windows(&mut state, &model);
        model.resize_other_on_set_width = Some((4, 0.7));
        model.clear_actions();
    }
    assert!(state.undo_valid());
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert!((model.widths[&4] - 0.7).abs() < 1e-9);
        let width_ids: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(width_ids, vec![1]);
    }
    server5.abort();
}

#[tokio::test]
async fn split_width_settle_wait_is_bounded_when_niri_never_applies() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(Some(1));
    model.delay_width_apply_reads = 1000;
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let started = std::time::Instant::now();
    let mut command = desktop_cmd("split", "3");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    let model = shared.lock().unwrap();
    let width_ids: Vec<u64> = model
        .actions
        .iter()
        .filter_map(|action| match action {
            Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
            _ => None,
        })
        .collect();
    assert_eq!(
        width_ids,
        vec![1, 3],
        "settle wait must not issue extra writes"
    );
    assert!(
        state.undo.is_none(),
        "unverified timeout must not record undo"
    );
    assert_eq!(model.focused, Some(1), "owned temporary focus is restored");
    assert!((model.widths[&1] - 1.0).abs() < 1e-9);
    server.abort();
}

#[tokio::test]
async fn split_timeout_keeps_conflicting_resize_and_handles_focus_outcomes() {
    // A is concurrently resized to 70% after its write: timeout must not record
    // undo, must preserve 70%, and restore temporary focus while still owned.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_width(1, 0.4);
    model.set_width(2, 0.5);
    model.set_width(3, 0.6);
    model.set_focus(Some(1));
    model.resize_other_on_set_width = Some((1, 0.70));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "3");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let mut model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![3], vec![2]]);
        assert!((model.widths[&1] - 0.70).abs() < 1e-9);
        assert!((model.widths[&3] - 0.5).abs() < 1e-9);
        assert_eq!(model.focused, Some(1));
        assert!(state.undo.is_none());
        let width_ids: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(width_ids, vec![1, 3]);
        model.clear_actions();
    }
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert!(model.actions.is_empty());
        assert!((model.widths[&1] - 0.70).abs() < 1e-9);
        assert_eq!(model.columns[&10], vec![vec![1], vec![3], vec![2]]);
    }
    server.abort();

    // Focus changes to C during the wait: timeout/conflict must not force focus.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_width(1, 0.4);
    model.set_width(2, 0.5);
    model.set_width(3, 0.6);
    model.set_focus(Some(1));
    model.resize_other_on_set_width = Some((1, 0.70));
    model.restore_focus_after_windows_reads = Some((2, 8));
    let (_dir2, path, shared, server2) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "3");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(
            model.focused,
            Some(2),
            "conflicting focus C must be retained"
        );
        assert!(state.undo.is_none());
        assert!((model.widths[&1] - 0.70).abs() < 1e-9);
        assert!(
            !model
                .actions
                .iter()
                .any(|action| matches!(action, Action::FocusWindow { id: 1 }))
        );
    }
    server2.abort();
}

#[tokio::test]
async fn undo_timeout_restores_owned_focus_without_overwriting_conflict() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("split", "4")).await;
    {
        let mut model = shared.lock().unwrap();
        sync_windows(&mut state, &model);
        model.resize_other_on_set_width = Some((1, 0.70));
        model.clear_actions();
    }
    assert!(state.undo_valid());
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3], vec![4]]);
        assert_eq!(
            model.focused,
            Some(1),
            "owned temporary focus must be restored"
        );
        assert!((model.widths[&1] - 0.70).abs() < 1e-9);
        assert!((model.widths[&4] - 1.0).abs() < 1e-9);
        assert!(state.undo.is_none());
        let width_ids: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(width_ids, vec![1, 4], "no retry writes after timeout");
    }
    server.abort();
}

#[tokio::test]
async fn undo_steal_focus_aborts_before_next_width_and_c_retains_focus() {
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("split", "4")).await;
    {
        let mut model = shared.lock().unwrap();
        sync_windows(&mut state, &model);
        model.steal_focus_on_set_width = Some(2);
        model.clear_actions();
    }
    assert!(state.undo_valid());
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3], vec![4]]);
        assert_eq!(model.focused, Some(2), "conflicting C must retain focus");
        assert!((model.widths[&1] - 1.0).abs() < 1e-9);
        assert!((model.widths[&4] - 0.5).abs() < 1e-9);
        assert!(state.undo.is_none());
        let width_ids: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(width_ids, vec![1], "only first write before focus conflict");
    }
    server.abort();
}

#[tokio::test]
async fn resize_during_move_not_overwritten_in_split_or_undo_both_directions() {
    // Forward split: chosen target resized during MoveColumnToIndex.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_width(1, 0.4);
    model.set_width(2, 0.5);
    model.set_width(3, 0.6);
    model.set_focus(Some(1));
    model.resize_on_move_index = Some((3, 0.70));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "3");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![3], vec![2]]);
        assert!((model.widths[&3] - 0.70).abs() < 1e-9);
        assert_eq!(model.focused, Some(1));
        assert!(state.undo.is_none());
        let width_ids: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(width_ids, vec![1]);
    }
    server.abort();

    // Reverse split: chosen target resized during MoveColumnToIndex.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_width(1, 0.4);
    model.set_width(2, 0.5);
    model.set_width(3, 0.6);
    model.set_focus(Some(3));
    model.resize_on_move_index = Some((1, 0.70));
    let (_dir2, path, shared, server2) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "1");
    command.input = "3".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![2], vec![1], vec![3]]);
        assert!((model.widths[&1] - 0.70).abs() < 1e-9);
        assert_eq!(model.focused, Some(3));
        assert!(state.undo.is_none());
        let width_ids: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(width_ids, vec![3]);
    }
    server2.abort();

    // Undo forward split: restored target resized during undo move.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    let (_dir3, path, shared, server3) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("split", "4")).await;
    {
        let mut model = shared.lock().unwrap();
        sync_windows(&mut state, &model);
        model.resize_on_move_index = Some((4, 0.70));
        model.clear_actions();
    }
    assert!(state.undo_valid());
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3], vec![4]]);
        assert!((model.widths[&4] - 0.70).abs() < 1e-9);
        assert_eq!(model.focused, Some(1));
        assert!(state.undo.is_none());
        let width_ids: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(width_ids, vec![1]);
    }
    server3.abort();

    // Undo reverse split: first restored target resized during undo move.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(4));
    let (_dir4, path, shared, server4) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "1");
    command.input = "4".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let mut model = shared.lock().unwrap();
        sync_windows(&mut state, &model);
        model.resize_on_move_index = Some((1, 0.70));
        model.clear_actions();
    }
    assert!(state.undo_valid());
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3], vec![4]]);
        assert!((model.widths[&1] - 0.70).abs() < 1e-9);
        assert_eq!(model.focused, Some(4));
        assert!(state.undo.is_none());
        let width_ids: Vec<u64> = model
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetWindowWidth { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert!(width_ids.is_empty());
    }
    server4.abort();
}

#[tokio::test]
async fn width_action_error_is_not_retried_and_restores_owned_focus() {
    // Split action failure: one attempt only, owned focus restored.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    model.reject_set_width = true;
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("split", "4");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        let attempts = model
            .actions
            .iter()
            .filter(|action| matches!(action, Action::SetWindowWidth { .. }))
            .count();
        assert_eq!(attempts, 1, "action error must not be retried");
        assert_eq!(model.focused, Some(1));
        assert!(state.undo.is_none());
    }
    server.abort();

    // Undo action failure: one attempt only, owned focus restored.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3], vec![4]]);
    model.set_focus(Some(1));
    let (_dir2, path, shared, server2) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    exec::handle_command(&path, &mut state, desktop_cmd("split", "4")).await;
    {
        let mut model = shared.lock().unwrap();
        sync_windows(&mut state, &model);
        model.reject_set_width = true;
        model.clear_actions();
    }
    assert!(state.undo_valid());
    exec::handle_command(&path, &mut state, desktop_cmd("undo", "")).await;
    {
        let model = shared.lock().unwrap();
        let attempts = model
            .actions
            .iter()
            .filter(|action| matches!(action, Action::SetWindowWidth { .. }))
            .count();
        assert_eq!(attempts, 1, "undo width error must not be retried");
        assert_eq!(model.focused, Some(1));
        assert!(state.undo.is_none());
    }
    server2.abort();
}

#[tokio::test]
async fn move_before_waits_for_restored_focus_and_rejects_conflicting_focus() {
    // Layer focus null, then restores to captured A: move proceeds and restores A.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(None);
    model.restore_focus_after_windows_reads = Some((1, 2));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("move-before", "2,1");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(model.columns[&10], vec![vec![2], vec![1], vec![3]]);
        assert_eq!(model.focused, Some(1));
    }
    server.abort();

    // Focus restores to conflicting C: stale A-relative move must not proceed.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(None);
    model.restore_focus_after_windows_reads = Some((3, 2));
    let (_dir2, path, shared, server2) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    shared.lock().unwrap().clear_actions();
    let mut command = desktop_cmd("move-before", "2,1");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    {
        let model = shared.lock().unwrap();
        assert!(model.actions.is_empty());
        assert_eq!(model.columns[&10], vec![vec![1], vec![2], vec![3]]);
        assert_eq!(model.focused, Some(3));
    }
    server2.abort();

    // Conflicting C already focused at dispatch also aborts.
    let mut model = LayoutModel::new();
    model.set_columns(10, vec![vec![1], vec![2], vec![3]]);
    model.set_focus(Some(3));
    let (_dir3, path, shared, server3) = start_layout_mock(model).await;
    let mut state = state_for(&shared.lock().unwrap());
    let mut command = desktop_cmd("move-before", "2,1");
    command.input = "1".to_string();
    exec::handle_command(&path, &mut state, command).await;
    assert!(shared.lock().unwrap().actions.is_empty());
    assert_eq!(shared.lock().unwrap().focused, Some(3));
    server3.abort();
}

#[tokio::test]
async fn scratchpad_focused_toggles_previous_and_existing_moves_to_terminal_workspace() {
    // Existing ghostty window focused -> FocusWindowPrevious.
    let mut model = LayoutModel::new();
    let mut terminal = workspace(12, 2, "eDP-1", false);
    terminal.name = Some("terminal".into());
    model.add_workspace(terminal);
    model.add_named_window(50, "niri.f1.ghostty");
    model.set_columns(12, vec![vec![50]]);
    model.set_focus(Some(50));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    let mut state = NiriState::default();
    exec::handle_command(&path, &mut state, desktop_cmd("scratchpad", "")).await;
    {
        let model = shared.lock().unwrap();
        assert_eq!(
            action_json(&model.actions),
            vec![serde_json::to_value(Action::FocusWindowPrevious {}).unwrap()]
        );
    }
    server.abort();

    // Existing ghostty on another workspace: move to terminal then focus.
    let mut model = LayoutModel::new();
    let mut terminal = workspace(12, 2, "eDP-1", false);
    terminal.name = Some("terminal".into());
    model.add_workspace(terminal);
    model.add_named_window(50, "niri.f1.ghostty");
    model.set_columns(10, vec![vec![1], vec![50]]);
    model.set_focus(Some(1));
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    exec::handle_command(&path, &mut state, desktop_cmd("scratchpad", "")).await;
    {
        let model = shared.lock().unwrap();
        let actions = action_json(&model.actions);
        assert!(
            actions.contains(
                &serde_json::to_value(Action::MoveWindowToWorkspace {
                    window_id: Some(50),
                    reference: WorkspaceReferenceArg::Id(12),
                    focus: false,
                })
                .unwrap()
            )
        );
        assert_eq!(
            actions.last().unwrap(),
            &serde_json::to_value(Action::FocusWindow { id: 50 }).unwrap()
        );
        assert_eq!(model.focused, Some(50));
    }
    server.abort();

    // No ghostty window: creates/named terminal, spawns and focuses the new window.
    let model = LayoutModel::new();
    let (_dir, path, shared, server) = start_layout_mock(model).await;
    exec::handle_command(&path, &mut state, desktop_cmd("scratchpad", "")).await;
    {
        let model = shared.lock().unwrap();
        let actions = action_json(&model.actions);
        assert!(
            actions
                .iter()
                .any(|value| value.to_string().contains("Spawn"))
        );
        assert!(
            actions
                .iter()
                .any(|value| value.to_string().contains("niri.f1.ghostty"))
        );
        assert_eq!(
            actions.last().unwrap(),
            &serde_json::to_value(Action::FocusWindow { id: 999 }).unwrap()
        );
        assert_eq!(model.focused, Some(999));
    }
    server.abort();
}
