//! Builds a complete Desktop view from the Niri snapshot state.

use super::plan;
use super::state::NiriState;
use crate::model::{
    Action, Command, Item, Panel, Row, Screen, Service, SplitSupport, Task, TaskActions, View,
};
use niri_ipc::{CastTarget, Output, Window, Workspace};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn cmd(state: &NiriState, verb: &str, target: impl Into<String>) -> Command {
    let mut command = Command::new(Service::Desktop, verb, target);
    command.epoch = state.epoch;
    command
}

fn with_focus_input(mut command: Command, focused_id: Option<u64>) -> Command {
    if let Some(focused) = focused_id {
        command.input = focused.to_string();
    }
    command
}

fn item_button(
    id: impl Into<String>,
    text: impl Into<String>,
    action: Action,
    tooltip: impl Into<String>,
) -> Item {
    Item {
        id: id.into(),
        text: text.into(),
        tooltip: tooltip.into(),
        left: action,
        ..Default::default()
    }
}

fn cmd_button(
    id: impl Into<String>,
    text: impl Into<String>,
    command: Option<Command>,
    tooltip: impl Into<String>,
) -> Item {
    let action = command.map_or(Action::None, Action::Send);
    item_button(id, text, action, tooltip)
}

fn view_error(state: &NiriState) -> Option<String> {
    if let Some(error) = &state.connection_error {
        Some(error.clone())
    } else if state.config_failed {
        Some("Niri config failed to load".to_string())
    } else {
        None
    }
}

fn presentation_focus(state: &NiriState) -> Option<u64> {
    if let Some(id) = plan::focused_window_id(&state.windows) {
        return Some(id);
    }
    let workspace = state
        .workspaces
        .values()
        .find(|workspace| workspace.is_focused)?;
    let active = workspace.active_window_id?;
    let window = state.windows.get(&active)?;
    (window.workspace_id == Some(workspace.id)).then_some(active)
}

fn focused_output(state: &NiriState) -> Option<String> {
    state
        .workspaces
        .values()
        .find(|ws| ws.is_focused)
        .and_then(|ws| ws.output.clone())
}

const RATE_ACTIVE_BACKGROUND: u32 = 0x63e1a2;
const RATE_ACTIVE_FOREGROUND: u32 = 0x10151c;

fn precise_hz(mhz: u32) -> String {
    let whole = mhz / 1000;
    let fraction = mhz % 1000;
    if fraction == 0 {
        format!("{whole}")
    } else {
        let mut digits = format!("{fraction:03}");
        while digits.ends_with('0') {
            digits.pop();
        }
        format!("{whole}.{digits}")
    }
}

fn rate_buttons(state: &NiriState, output: &Output) -> Vec<Item> {
    let Some(current) = plan::current_mode(output) else {
        return Vec::new();
    };
    let rates = plan::rates_at_current_resolution(output);
    let mut rounded_counts: BTreeMap<u32, usize> = BTreeMap::new();
    for &mhz in &rates {
        *rounded_counts.entry(plan::round_hz(mhz)).or_default() += 1;
    }
    rates
        .into_iter()
        .map(|mhz| {
            let active = mhz == current.refresh_rate;
            let rounded = plan::round_hz(mhz);
            let hz = if rounded_counts.get(&rounded).copied().unwrap_or(0) > 1 {
                precise_hz(mhz)
            } else {
                rounded.to_string()
            };
            let label = format!("{hz} Hz");
            let mut item = Item {
                id: format!("rate-{}-{mhz}", output.name),
                text: label.clone(),
                tooltip: if active {
                    format!("Active refresh rate on {}: {label}", output.name)
                } else {
                    format!("Set {} to {label}", output.name)
                },
                left: Action::Send(cmd(state, "set-rate", format!("{},{}", output.name, mhz))),
                ..Default::default()
            };
            if active {
                item.background = Some(RATE_ACTIVE_BACKGROUND);
                item.foreground = Some(RATE_ACTIVE_FOREGROUND);
            }
            item
        })
        .collect()
}

fn workspace_label(workspace: &Workspace) -> String {
    workspace
        .name
        .clone()
        .unwrap_or_else(|| workspace.idx.to_string())
}

fn workspaces_on_output<'a>(state: &'a NiriState, output_name: &str) -> Vec<&'a Workspace> {
    let mut workspaces: Vec<&Workspace> = state
        .workspaces
        .values()
        .filter(|ws| ws.output.as_deref() == Some(output_name))
        .collect();
    workspaces.sort_by_key(|ws| ws.idx);
    workspaces
}

fn is_scratchpad_workspace(workspace: &Workspace) -> bool {
    workspace.name.as_deref() == Some(plan::SCRATCHPAD_WORKSPACE)
}

fn workspace_scratchpad_active(state: &NiriState, workspace: &Workspace) -> bool {
    if !is_scratchpad_workspace(workspace) {
        return false;
    }
    let Some(active_window_id) = workspace.active_window_id else {
        return false;
    };
    state.windows.get(&active_window_id).is_some_and(|window| {
        window.workspace_id == Some(workspace.id)
            && window.app_id.as_deref() == Some(plan::SCRATCHPAD_APP_ID)
    })
}

fn displayed_workspace<'a>(
    state: &'a NiriState,
    output_name: &str,
    visible_workspaces: &BTreeSet<u64>,
) -> Option<&'a Workspace> {
    let on_output = workspaces_on_output(state, output_name);
    if let Some(active) = on_output.iter().copied().find(|ws| ws.is_active) {
        if workspace_scratchpad_active(state, active) {
            // This output's scratchpad is active; keep its usual populated
            // ordinary workspace visible even when keyboard focus moves to a
            // layer surface or another display.
            if let Some(id) = state.last_ordinary_ws.get(output_name)
                && let Some(ws) = state.workspaces.get(id)
                && ws.output.as_deref() == Some(output_name)
                && !is_scratchpad_workspace(ws)
                && visible_workspaces.contains(&ws.id)
            {
                return Some(ws);
            }
            if let Some(ws) = on_output
                .iter()
                .copied()
                .filter(|ws| !is_scratchpad_workspace(ws) && visible_workspaces.contains(&ws.id))
                .min_by_key(|ws| ws.idx)
            {
                return Some(ws);
            }
        }
        // Without another populated ordinary workspace, keep showing the
        // active workspace: for a terminal workspace this exposes its normal
        // app windows instead of falling through to an empty reserve.
        return Some(active);
    }
    if let Some(id) = state.last_ordinary_ws.get(output_name)
        && let Some(ws) = state.workspaces.get(id)
        && ws.output.as_deref() == Some(output_name)
        && !is_scratchpad_workspace(ws)
    {
        return Some(ws);
    }
    if let Some(ws) = on_output
        .iter()
        .copied()
        .filter(|ws| visible_workspaces.contains(&ws.id))
        .min_by_key(|ws| ws.idx)
    {
        return Some(ws);
    }
    on_output
        .iter()
        .copied()
        .find(|ws| !is_scratchpad_workspace(ws))
        .or_else(|| on_output.first().copied())
}

fn task_from_window(
    window: &Window,
    workspace_id: u64,
    casting: &BTreeSet<u64>,
    stacked: bool,
) -> Task {
    // Niri uses one-based tile positions. Include hidden siblings when
    // deciding if this window is the sole occupant of its column.
    let split = if window.is_floating {
        SplitSupport::Unsupported
    } else if stacked {
        SplitSupport::Stacked
    } else if matches!(plan::tiled_pos(window), Some((1.., 1))) {
        SplitSupport::Available
    } else {
        SplitSupport::Unknown
    };
    Task {
        id: window.id,
        title: truncate(window.title.as_deref().unwrap_or(""), 512),
        app_id: truncate(window.app_id.as_deref().unwrap_or(""), 256),
        workspace: workspace_id,
        actions: TaskActions {
            cycle: !window.is_floating,
            maximize: true,
            reorder: !window.is_floating,
            stack: !window.is_floating,
            split,
        },
        focused: window.is_focused,
        urgent: window.is_urgent,
        casting: casting.contains(&window.id),
        floating: window.is_floating,
    }
}

fn build_tasks_and_workspace(
    state: &NiriState,
    output_name: &str,
    hidden: &[String],
    casting: &BTreeSet<u64>,
    visible_workspaces: &BTreeSet<u64>,
    shared: &ViewShared,
) -> (Vec<Task>, Option<Item>) {
    let Some(displayed) = displayed_workspace(state, output_name, visible_workspaces) else {
        return (Vec::new(), None);
    };
    let mut visible: Vec<_> = state
        .windows
        .values()
        .filter(|window| window.workspace_id == Some(displayed.id))
        .filter(|window| !plan::is_hidden(window.app_id.as_deref(), hidden))
        .collect();
    visible.sort_unstable_by_key(|window| {
        let (column, tile) = plan::tiled_pos(window).unwrap_or((usize::MAX, 0));
        (window.is_floating, column, tile, window.id)
    });
    let tasks = visible
        .into_iter()
        .map(|window| task_from_window(window, displayed.id, casting, shared.is_stacked(window.id)))
        .collect();

    let ordinary_count = workspaces_on_output(state, output_name)
        .into_iter()
        .filter(|ws| visible_workspaces.contains(&ws.id))
        .count();
    let workspace_item = if ordinary_count > 1 {
        let label = workspace_label(displayed);
        let on_output = workspaces_on_output(state, output_name);
        let mut tooltip = format!("Workspaces on {output_name}");
        for ws in &on_output {
            if visible_workspaces.contains(&ws.id) || ws.id == displayed.id {
                let marker = if ws.id == displayed.id { "• " } else { "  " };
                let mut suffix = String::new();
                if is_scratchpad_workspace(ws) {
                    suffix.push_str(" (scratchpad)");
                }
                if ws.is_urgent {
                    suffix.push_str(" (urgent)");
                }
                tooltip.push_str(&format!("\n{marker}{}{suffix}", workspace_label(ws)));
            }
        }
        Some(Item {
            id: format!("workspace-{output_name}"),
            text: format!("{label} ({ordinary_count})"),
            tooltip,
            left: Action::Panel("workspaces".to_string()),
            ..Default::default()
        })
    } else {
        None
    };

    (tasks, workspace_item)
}

struct WindowColumn {
    slot: usize,
    members: Arc<Vec<u64>>,
}

struct ViewShared {
    casting: BTreeSet<u64>,
    cast_sessions: BTreeMap<u64, Vec<u64>>,
    visible_workspaces: BTreeSet<u64>,
    visible_counts: BTreeMap<u64, usize>,
    columns_by_ws: BTreeMap<u64, Vec<plan::ColumnInfo>>,
    window_column: BTreeMap<u64, WindowColumn>,
    focused_id: Option<u64>,
    undo_valid: bool,
}

impl ViewShared {
    fn is_stacked(&self, window_id: u64) -> bool {
        self.window_column
            .get(&window_id)
            .is_some_and(|column| column.members.len() > 1)
    }

    fn build(state: &NiriState, hidden: &[String]) -> Self {
        let mut grouped: BTreeMap<u64, BTreeMap<usize, Vec<(usize, u64)>>> = BTreeMap::new();
        let mut visible_counts: BTreeMap<u64, usize> = BTreeMap::new();
        for window in state.windows.values() {
            if let Some(workspace_id) = window.workspace_id {
                if !plan::is_hidden(window.app_id.as_deref(), hidden) {
                    *visible_counts.entry(workspace_id).or_insert(0) += 1;
                }
                if let Some((column, tile)) = plan::tiled_pos(window) {
                    grouped
                        .entry(workspace_id)
                        .or_default()
                        .entry(column)
                        .or_default()
                        .push((tile, window.id));
                }
            }
        }
        let mut columns_by_ws: BTreeMap<u64, Vec<plan::ColumnInfo>> = BTreeMap::new();
        let mut window_column: BTreeMap<u64, WindowColumn> = BTreeMap::new();
        for (workspace_id, columns) in grouped {
            let mut list = Vec::with_capacity(columns.len());
            for (slot, (column, mut members)) in columns.into_iter().enumerate() {
                members.sort_by_key(|(tile, id)| (*tile, *id));
                let ids: Arc<Vec<u64>> = Arc::new(members.iter().map(|(_, id)| *id).collect());
                for id in ids.iter() {
                    window_column.insert(
                        *id,
                        WindowColumn {
                            slot,
                            members: Arc::clone(&ids),
                        },
                    );
                }
                list.push(plan::ColumnInfo {
                    index: column,
                    members,
                });
            }
            columns_by_ws.insert(workspace_id, list);
        }

        let mut cast_sessions: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for cast in state.casts.values() {
            if let CastTarget::Window { id } = &cast.target {
                cast_sessions.entry(*id).or_default().push(cast.session_id);
            }
        }
        for sessions in cast_sessions.values_mut() {
            sessions.sort_unstable();
            sessions.dedup();
        }
        let casting: BTreeSet<u64> = cast_sessions.keys().copied().collect();
        let visible_workspaces: BTreeSet<u64> = visible_counts.keys().copied().collect();
        Self {
            casting,
            cast_sessions,
            visible_workspaces,
            visible_counts,
            columns_by_ws,
            window_column,
            focused_id: presentation_focus(state),
            undo_valid: state.undo_valid(),
        }
    }
}

#[allow(dead_code)]
pub fn build_view(state: &NiriState, hidden: &[String]) -> View {
    build_view_for_panel(state, hidden, None)
}

pub fn build_view_for_panel(
    state: &NiriState,
    hidden: &[String],
    selected_panel: Option<&str>,
) -> View {
    let shared = ViewShared::build(state, hidden);
    let focused_output = focused_output(state);

    let mut screens = Vec::new();
    let mut task_ids: BTreeSet<u64> = BTreeSet::new();
    for output in state.outputs.values() {
        let Some(logical) = output.logical else {
            continue;
        };
        let rates = rate_buttons(state, output);
        let (tasks, workspace) = if state.ready() {
            build_tasks_and_workspace(
                state,
                &output.name,
                hidden,
                &shared.casting,
                &shared.visible_workspaces,
                &shared,
            )
        } else {
            (Vec::new(), None)
        };
        for task in &tasks {
            task_ids.insert(task.id);
        }
        screens.push(Screen {
            name: output.name.clone(),
            x: logical.x,
            y: logical.y,
            width: logical.width,
            height: logical.height,
            tasks,
            workspace,
            rates,
            epoch: state.epoch,
            focused: focused_output.as_deref() == Some(output.name.as_str()),
            global_focus: shared.focused_id,
            focus_revision: state.focus_revision,
        });
    }

    let items = BTreeMap::new();
    let mut panels = BTreeMap::new();
    panels.insert(
        "workspaces".to_string(),
        build_workspaces_panel(state, hidden, &shared),
    );
    panels.insert("display".to_string(), build_display_panel(state));
    panels.insert("casts".to_string(), build_casts_panel(state));
    panels.insert("config".to_string(), build_config_panel(state));
    panels.insert("screenshot".to_string(), build_screenshot_panel(state));
    for id in task_ids {
        let key = format!("window-{id}");
        let panel = if selected_panel == Some(key.as_str()) {
            build_window_panel(state, id, &shared)
        } else {
            Some(Panel {
                title: format!("Window {id}"),
                radio: None,
                rows: Vec::new(),
            })
        };
        if let Some(panel) = panel {
            panels.insert(key, panel);
        }
    }
    View {
        items,
        panels,
        screens,
        error: view_error(state),
        ..View::default()
    }
}

fn build_workspaces_panel(state: &NiriState, hidden: &[String], shared: &ViewShared) -> Panel {
    let mut rows = Vec::new();
    let outputs: BTreeSet<String> = state
        .outputs
        .keys()
        .cloned()
        .chain(state.workspaces.values().filter_map(|ws| ws.output.clone()))
        .collect();
    if outputs.is_empty() {
        rows.push(Row::Text("No outputs".to_string()));
    }
    for output in outputs {
        let shown: Vec<&Workspace> = workspaces_on_output(state, &output)
            .into_iter()
            .filter(|ws| ws.is_active || shared.visible_counts.contains_key(&ws.id))
            .collect();
        rows.push(Row::Heading(output));
        if shown.is_empty() {
            rows.push(Row::Text("No workspaces with windows".to_string()));
            continue;
        }
        let buttons: Vec<Item> = shown
            .iter()
            .copied()
            .map(|ws| {
                let label = workspace_label(ws);
                let text = if ws.is_active {
                    format!("• {label}")
                } else {
                    label.clone()
                };
                let count = shared.visible_counts.get(&ws.id).copied().unwrap_or(0);
                let mut tooltip = format!("Switch to {label} ({count} windows)");
                if is_scratchpad_workspace(ws) {
                    tooltip.push_str(" — scratchpad");
                }
                if ws.is_urgent {
                    tooltip.push_str(" — urgent");
                }
                cmd_button(
                    format!("workspace-{}", ws.id),
                    text,
                    Some(cmd(state, "workspace", ws.id.to_string())),
                    tooltip,
                )
            })
            .collect();
        rows.push(Row::Buttons(buttons));
        // When the active terminal workspace is driven by the F1 scratchpad,
        // switching to the workspace is a no-op; expose its visible normal
        // apps by explicit window ID so they can take focus and become visible.
        for ws in shown.iter().copied() {
            if !(ws.is_active && workspace_scratchpad_active(state, ws)) {
                continue;
            }
            let mut windows: Vec<&Window> = state
                .windows
                .values()
                .filter(|window| window.workspace_id == Some(ws.id))
                .filter(|window| !plan::is_hidden(window.app_id.as_deref(), hidden))
                .collect();
            if windows.is_empty() {
                continue;
            }
            windows.sort_by_key(|window| window.id);
            let focus_buttons: Vec<Item> = windows
                .into_iter()
                .map(|window| {
                    let title = window
                        .title
                        .as_deref()
                        .filter(|title| !title.is_empty())
                        .or_else(|| window.app_id.as_deref().filter(|app_id| !app_id.is_empty()))
                        .map(|text| truncate(text, 48))
                        .unwrap_or_else(|| format!("Window {}", window.id));
                    cmd_button(
                        format!("workspace-{}-window-{}", ws.id, window.id),
                        title,
                        Some(cmd(state, "focus", window.id.to_string())),
                        format!("Focus window {} on {}", window.id, workspace_label(ws)),
                    )
                })
                .collect();
            rows.push(Row::Buttons(focus_buttons));
        }
    }

    rows.push(Row::Separator);
    rows.push(Row::Buttons(vec![
        cmd_button(
            "overview",
            if state.overview_open {
                "Close overview"
            } else {
                "Overview"
            },
            Some(cmd(state, "overview", "")),
            if state.overview_open {
                "Close Niri overview"
            } else {
                "Open Niri overview"
            },
        ),
        item_button(
            "open-screenshot-panel",
            "Screenshot",
            Action::Panel("screenshot".to_string()),
            "Open screenshot actions",
        ),
        item_button(
            "open-casts-panel",
            "Sharing",
            Action::Panel("casts".to_string()),
            "Open sharing controls",
        ),
        item_button(
            "open-config-panel",
            "Niri config",
            Action::Panel("config".to_string()),
            if state.config_failed {
                "Niri config failed to load"
            } else {
                "Niri config loaded"
            },
        ),
    ]));
    let undo_command = shared.undo_valid.then(|| cmd(state, "undo", ""));
    let undo_tooltip = if shared.undo_valid {
        "Restore the previous column order, widths and focus"
    } else {
        "The previous layout no longer matches"
    };
    rows.push(Row::Buttons(vec![cmd_button(
        "undo",
        state
            .undo
            .as_ref()
            .map(|record| record.kind.label())
            .unwrap_or("Undo"),
        undo_command,
        undo_tooltip,
    )]));

    Panel {
        title: "Workspaces".to_string(),
        radio: None,
        rows,
    }
}

fn build_display_panel(state: &NiriState) -> Panel {
    let mut rows = Vec::new();
    if state.outputs.is_empty() {
        rows.push(Row::Text("No outputs".to_string()));
    }
    for (index, output) in state.outputs.values().enumerate() {
        if index > 0 {
            rows.push(Row::Separator);
        }
        rows.push(Row::Heading(output.name.clone()));
        match plan::current_mode(output) {
            Some(mode) => {
                rows.push(Row::Text(format!(
                    "{}×{} @ {} Hz",
                    mode.width,
                    mode.height,
                    plan::round_hz(mode.refresh_rate)
                )));
                if let Some(logical) = output.logical {
                    rows.push(Row::Text(format!(
                        "{}×{} logical, scale {}",
                        logical.width, logical.height, logical.scale
                    )));
                }
                let rates = plan::rates_at_current_resolution(output);
                let mut buttons = Vec::new();
                for mhz in rates {
                    let text = if mhz == mode.refresh_rate {
                        format!("{} Hz (current)", plan::round_hz(mhz))
                    } else {
                        format!("{} Hz", plan::round_hz(mhz))
                    };
                    buttons.push(cmd_button(
                        format!("rate-{}-{mhz}", output.name),
                        text,
                        Some(cmd(state, "set-rate", format!("{},{}", output.name, mhz))),
                        format!("Set {} Hz", plan::round_hz(mhz)),
                    ));
                }
                if !buttons.is_empty() {
                    rows.push(Row::Buttons(buttons));
                }
                rows.push(Row::Buttons(vec![
                    cmd_button(
                        format!("rate-next-{}", output.name),
                        "Next refresh rate",
                        Some(cmd(state, "rate", output.name.as_str())),
                        "Cycle to the next advertised rate at this resolution",
                    ),
                    cmd_button(
                        format!("cast-output-{}", output.name),
                        "Share output",
                        Some(cmd(state, "cast-output", output.name.as_str())),
                        "Set the dynamic cast target to this output",
                    ),
                ]));
            }
            None => rows.push(Row::Text("Disabled or no current mode".to_string())),
        }
    }
    Panel {
        title: "Displays".to_string(),
        radio: None,
        rows,
    }
}

fn build_casts_panel(state: &NiriState) -> Panel {
    let mut rows = Vec::new();
    if state.casts.is_empty() {
        rows.push(Row::Text("No screencasts".to_string()));
    }
    for cast in state.casts.values() {
        let target = match &cast.target {
            CastTarget::Nothing {} => "No target".to_string(),
            CastTarget::Output { name } => format!("Output {name}"),
            CastTarget::Window { id } => match state
                .windows
                .get(id)
                .and_then(|window| window.title.as_deref())
            {
                Some(title) => format!("Window {id}: {}", truncate(title, 80)),
                None => format!("Window {id}"),
            },
        };
        let status = if cast.is_active {
            "streaming"
        } else {
            "paused"
        };
        let dynamic = if cast.is_dynamic_target {
            " · dynamic target"
        } else {
            ""
        };
        rows.push(Row::Text(format!("{target} — {status}{dynamic}")));
        let mut buttons = vec![cmd_button(
            format!("cast-stop-{}", cast.stream_id),
            "Stop",
            Some(cmd(state, "stop-cast", cast.session_id.to_string())),
            "Stop this screencast session",
        )];
        if cast.is_dynamic_target {
            buttons.push(cmd_button(
                format!("cast-clear-{}", cast.stream_id),
                "Clear target",
                Some(cmd(state, "clear-cast", "")),
                "Clear the dynamic cast target",
            ));
        }
        rows.push(Row::Buttons(buttons));
    }
    rows.push(Row::Separator);
    let mut share_buttons = vec![
        cmd_button(
            "cast-focused-window",
            "Share focused window",
            Some(cmd(state, "cast-window", "")),
            "Set the dynamic cast target to the focused window",
        ),
        cmd_button(
            "cast-clear",
            "Clear dynamic target",
            Some(cmd(state, "clear-cast", "")),
            "Clear the dynamic cast target",
        ),
    ];
    for output in state.outputs.values() {
        share_buttons.push(cmd_button(
            format!("cast-output-{}", output.name),
            format!("Share {}", output.name),
            Some(cmd(state, "cast-output", output.name.as_str())),
            "Set the dynamic cast target to this output",
        ));
    }
    rows.push(Row::Buttons(share_buttons));
    Panel {
        title: "Sharing".to_string(),
        radio: None,
        rows,
    }
}

fn build_config_panel(state: &NiriState) -> Panel {
    let status = if state.config_failed {
        "Niri config failed to load."
    } else {
        "Niri config is loaded."
    };
    Panel {
        title: "Niri config".to_string(),
        radio: None,
        rows: vec![
            Row::Text(status.to_string()),
            Row::Buttons(vec![cmd_button(
                "config-reload",
                "Reload config",
                Some(cmd(state, "reload-config", "")),
                "Ask Niri to reload its config file",
            )]),
        ],
    }
}

fn build_screenshot_panel(state: &NiriState) -> Panel {
    let mut rows = vec![Row::Buttons(vec![
        cmd_button(
            "screenshot-ui",
            "Screenshot UI",
            Some(cmd(state, "screenshot-ui", "")),
            "Open Niri's interactive screenshot UI",
        ),
        cmd_button(
            "screenshot-screen",
            "Screenshot screen",
            Some(cmd(state, "screenshot-screen", "")),
            "Screenshot the focused screen",
        ),
        cmd_button(
            "screenshot-window-focused",
            "Screenshot focused window",
            Some(cmd(state, "screenshot-window", "")),
            "Screenshot the focused window",
        ),
    ])];
    if let Some(path) = &state.last_screenshot {
        rows.push(Row::Separator);
        rows.push(Row::Text(format!(
            "Last screenshot: {}",
            truncate(path, 256)
        )));
    }
    Panel {
        title: "Screenshot".to_string(),
        radio: None,
        rows,
    }
}

fn build_window_panel(state: &NiriState, window_id: u64, shared: &ViewShared) -> Option<Panel> {
    let window = state.windows.get(&window_id)?;
    let focused_id = shared.focused_id;
    let focused_window = focused_id.and_then(|id| state.windows.get(&id).cloned());
    let tiled = !window.is_floating;
    let workspace_id = window.workspace_id;
    let tiled_pos = plan::tiled_pos(window);
    let column_info = shared.window_column.get(&window_id);
    let column_members: Vec<u64> = column_info
        .map(|column| column.members.as_ref().clone())
        .unwrap_or_default();
    let stacked = tiled && column_members.len() > 1;
    let column_slot = column_info.map(|column| column.slot);
    let column_count = workspace_id
        .and_then(|id| shared.columns_by_ws.get(&id))
        .map(Vec::len)
        .unwrap_or(0);

    let id_text = window_id.to_string();
    let title = window
        .title
        .as_deref()
        .filter(|title| !title.is_empty())
        .map(|title| truncate(title, 128))
        .unwrap_or_else(|| format!("Window {window_id}"));

    let mut meta = Vec::new();
    if let Some(app_id) = window.app_id.as_deref().filter(|id| !id.is_empty()) {
        meta.push(truncate(app_id, 64));
    }
    if window.is_floating {
        meta.push("Floating".to_string());
    } else if let Some((column, tile)) = tiled_pos {
        meta.push(format!("Column {column}, tile {tile}"));
    }
    if window.is_urgent {
        meta.push("Urgent".to_string());
    }
    if shared.casting.contains(&window_id) {
        meta.push("Sharing".to_string());
    }

    let mut rows = vec![Row::Heading(title), Row::Text(meta.join(" · "))];

    rows.push(Row::Buttons(vec![
        cmd_button(
            format!("window-{window_id}-focus"),
            "Focus",
            Some(cmd(state, "focus", &id_text)),
            "Focus this window",
        ),
        cmd_button(
            format!("window-{window_id}-close"),
            "Close",
            Some(cmd(state, "close", &id_text)),
            "Close this window",
        ),
    ]));

    if let Some([width, height]) = state.tile_dimensions(window) {
        for (label, verb, dimension) in [
            ("Width", "width-step", width),
            ("Height", "height-step", height),
        ] {
            rows.push(Row::Slider {
                label: label.into(),
                value: dimension.percent(),
                min: 5,
                max: 100,
                command: cmd(state, verb, &id_text),
            });
        }
    }

    let cycle_disabled = if window.is_floating {
        Some("Width cycling is unavailable for floating windows")
    } else {
        None
    };
    let tab_disabled = if window.is_floating {
        Some("Tabbed columns apply to tiled windows")
    } else {
        None
    };
    rows.push(Row::Buttons(vec![
        cmd_button(
            format!("window-{window_id}-maximize"),
            "Maximize",
            Some(cmd(state, "maximize", &id_text)),
            "Maximize to the screen edges",
        ),
        cmd_button(
            format!("window-{window_id}-cycle"),
            "Cycle width",
            cycle_disabled
                .is_none()
                .then(|| cmd(state, "cycle", &id_text)),
            cycle_disabled.unwrap_or("Cycle width: maximized, half, third"),
        ),
        cmd_button(
            format!("window-{window_id}-float"),
            "Float",
            Some(cmd(state, "float", &id_text)),
            "Toggle floating",
        ),
        cmd_button(
            format!("window-{window_id}-center"),
            "Center",
            Some(cmd(state, "center", &id_text)),
            "Center this window",
        ),
    ]));
    rows.push(Row::Buttons(vec![
        cmd_button(
            format!("window-{window_id}-tab"),
            "Tab column",
            tab_disabled
                .is_none()
                .then(|| with_focus_input(cmd(state, "tab", &id_text), focused_id)),
            tab_disabled.unwrap_or("Toggle tabbed display for this column"),
        ),
        cmd_button(
            format!("window-{window_id}-detach"),
            "Detach",
            stacked.then(|| with_focus_input(cmd(state, "detach", &id_text), focused_id)),
            if stacked {
                "Move this window out of its column"
            } else {
                "Window is not stacked in a column"
            },
        ),
        cmd_button(
            format!("window-{window_id}-urgent"),
            if window.is_urgent {
                "Clear urgent"
            } else {
                "Mark urgent"
            },
            Some(cmd(
                state,
                if window.is_urgent {
                    "unset-urgent"
                } else {
                    "set-urgent"
                },
                &id_text,
            )),
            "Change this window's urgency flag",
        ),
    ]));

    let (split_command, split_tooltip) = match focused_id {
        None => (None, "No focused window to split with"),
        Some(focused) if focused == window_id => (None, "Choose another window to split with"),
        Some(_) => match focused_window.as_ref() {
            Some(focused) if focused.is_floating => (None, "The focused window is floating"),
            Some(_) if window.is_floating => (None, "Floating windows cannot be split"),
            Some(focused) if focused.workspace_id != window.workspace_id => {
                (None, "Both windows must be on the same workspace")
            }
            _ if tiled_pos.is_none() => (None, "The window is not in a tiled column"),
            _ if stacked => (None, "Detach stacked windows before splitting"),
            _ if focused_id.is_some_and(|focused| shared.is_stacked(focused)) => {
                (None, "Detach the focused column before splitting")
            }
            _ => (
                Some(cmd(state, "split", &id_text)),
                "Split the focused window and this window into halves",
            ),
        },
    };

    let split_command = split_command.map(|command| with_focus_input(command, focused_id));
    let focused_ok = focused_id.is_some_and(|id| id != window_id)
        && tiled_pos.is_some()
        && focused_window.is_some_and(|focused| !focused.is_floating);
    let (move_before_cmd, move_after_cmd, stack_cmd, pair_tooltip) = match focused_id {
        Some(focused) if focused_ok => (
            Some(with_focus_input(
                cmd(state, "move-before", format!("{window_id},{focused}")),
                focused_id,
            )),
            Some(with_focus_input(
                cmd(state, "move-after", format!("{window_id},{focused}")),
                focused_id,
            )),
            Some(with_focus_input(
                cmd(state, "stack", format!("{window_id},{focused}")),
                focused_id,
            )),
            "Use the focused window as the other column",
        ),
        _ => (None, None, None, "Needs another focused tiled window"),
    };

    rows.push(Row::Buttons(vec![
        cmd_button(
            format!("window-{window_id}-split"),
            "Split with focused",
            split_command,
            split_tooltip,
        ),
        cmd_button(
            format!("window-{window_id}-move-before"),
            "Before focused",
            move_before_cmd,
            pair_tooltip,
        ),
        cmd_button(
            format!("window-{window_id}-move-after"),
            "After focused",
            move_after_cmd,
            pair_tooltip,
        ),
        cmd_button(
            format!("window-{window_id}-stack"),
            "Stack with focused",
            stack_cmd,
            pair_tooltip,
        ),
    ]));

    let edge_reason = if !tiled {
        "Floating windows have no column"
    } else if column_slot.is_none() {
        "The window is not in a tiled column"
    } else {
        ""
    };
    let can_left = tiled && column_slot.is_some_and(|slot| slot > 0);
    let can_right = tiled && column_slot.is_some_and(|slot| slot + 1 < column_count);
    rows.push(Row::Buttons(vec![
        cmd_button(
            format!("window-{window_id}-move-left"),
            "Move left",
            can_left.then(|| with_focus_input(cmd(state, "move-left", &id_text), focused_id)),
            if can_left {
                "Move this column left"
            } else if edge_reason.is_empty() {
                "Already at the left edge"
            } else {
                edge_reason
            },
        ),
        cmd_button(
            format!("window-{window_id}-move-right"),
            "Move right",
            can_right.then(|| with_focus_input(cmd(state, "move-right", &id_text), focused_id)),
            if can_right {
                "Move this column right"
            } else if edge_reason.is_empty() {
                "Already at the right edge"
            } else {
                edge_reason
            },
        ),
        cmd_button(
            format!("window-{window_id}-move-first"),
            "Move first",
            can_left.then(|| with_focus_input(cmd(state, "move-first", &id_text), focused_id)),
            if can_left {
                "Move this column to the start"
            } else if edge_reason.is_empty() {
                "Already the first column"
            } else {
                edge_reason
            },
        ),
        cmd_button(
            format!("window-{window_id}-move-last"),
            "Move last",
            can_right.then(|| with_focus_input(cmd(state, "move-last", &id_text), focused_id)),
            if can_right {
                "Move this column to the end"
            } else if edge_reason.is_empty() {
                "Already the last column"
            } else {
                edge_reason
            },
        ),
    ]));

    rows.push(Row::Buttons(vec![
        cmd_button(
            format!("window-{window_id}-screenshot"),
            "Screenshot window",
            Some(cmd(state, "screenshot-window", &id_text)),
            "Save a screenshot of this window",
        ),
        cmd_button(
            format!("window-{window_id}-share"),
            "Share window",
            Some(cmd(state, "cast-window", &id_text)),
            "Set the dynamic cast target to this window",
        ),
    ]));
    let sessions = shared
        .cast_sessions
        .get(&window_id)
        .cloned()
        .unwrap_or_default();
    if !sessions.is_empty() {
        let single_session = sessions.len() == 1;
        let stop_buttons: Vec<Item> = sessions
            .into_iter()
            .map(|session| {
                let label = if single_session {
                    "Stop sharing".to_string()
                } else {
                    format!("Stop sharing ({session})")
                };
                cmd_button(
                    format!("window-{window_id}-stop-cast-{session}"),
                    label,
                    Some(cmd(state, "stop-cast", session.to_string())),
                    "Stop the screencast session sharing this window",
                )
            })
            .collect();
        rows.push(Row::Buttons(stop_buttons));
    }

    if shared.undo_valid
        && let Some(record) = state.undo.as_ref()
        && record.affected_ids.contains(&window_id)
    {
        rows.push(Row::Separator);
        rows.push(Row::Buttons(vec![cmd_button(
            format!("window-{window_id}-undo"),
            record.kind.label(),
            Some(cmd(state, "undo", &id_text)),
            "Restore the previous column order, widths and focus",
        )]));
    }

    Some(Panel {
        title: format!("Window {window_id}"),
        radio: None,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Action, Row};
    use niri_ipc::{
        Cast, CastKind, LogicalOutput, Mode, Output, Transform, Window, WindowLayout, Workspace,
    };

    fn output(name: &str, x: i32, width: u32) -> Output {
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
                scale: 1.5,
                transform: Transform::Normal,
            }),
        }
    }

    fn workspace(id: u64, idx: u8, output: &str, name: Option<&str>, active: bool) -> Workspace {
        Workspace {
            id,
            idx,
            name: name.map(str::to_string),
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
                tile_size: (960.0, 1080.0),
                window_size: (960, 1080),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: None,
        }
    }

    fn floating(mut window: Window) -> Window {
        window.is_floating = true;
        window.layout.pos_in_scrolling_layout = None;
        window
    }

    fn ready_state() -> NiriState {
        let mut state = NiriState::default();
        state.apply_outputs(
            [
                ("eDP-1".to_string(), output("eDP-1", 0, 1800)),
                ("HDMI-A-1".to_string(), output("HDMI-A-1", 1800, 1920)),
            ]
            .into_iter()
            .collect(),
        );
        state.apply_event(niri_ipc::Event::WorkspacesChanged {
            workspaces: vec![
                workspace(10, 1, "eDP-1", None, true),
                workspace(11, 2, "eDP-1", None, false),
                workspace(12, 3, "eDP-1", Some("terminal"), false),
                workspace(20, 1, "HDMI-A-1", None, true),
            ],
        });
        let mut focused = window(1, "Editor", 10, 1, 1);
        focused.is_focused = true;
        let mut urgent = window(2, "Urgent", 10, 2, 1);
        urgent.is_urgent = true;
        let mut stack_a = window(3, "StackA", 10, 3, 1);
        stack_a.layout.pos_in_scrolling_layout = Some((3, 1));
        let stack_b = window(4, "StackB", 10, 3, 2);
        let float = floating(window(5, "Float", 10, 0, 0));
        let hidden = window(6, "xwaylandvideobridge", 10, 4, 1);
        let ghostty = window(7, "niri.f1.ghostty", 12, 1, 1);
        let other_ws = window(8, "Other", 11, 1, 1);
        let remote = window(9, "Remote", 20, 1, 1);
        state.apply_event(niri_ipc::Event::WindowsChanged {
            windows: vec![
                focused, urgent, stack_a, stack_b, float, hidden, ghostty, other_ws, remote,
            ],
        });
        state.apply_event(niri_ipc::Event::CastsChanged {
            casts: vec![Cast {
                stream_id: 50,
                session_id: 500,
                kind: CastKind::PipeWire,
                target: CastTarget::Window { id: 1 },
                is_dynamic_target: true,
                is_active: true,
                pid: None,
                pw_node_id: None,
            }],
        });
        state
    }

    #[test]
    fn only_known_single_tiles_advertise_splits() {
        for position in [None, Some((0, 1)), Some((2, 0)), Some((2, 2))] {
            let mut state = ready_state();
            state
                .windows
                .get_mut(&2)
                .unwrap()
                .layout
                .pos_in_scrolling_layout = position;
            let view = build_view(&state, &[]);
            let task = view
                .screens
                .iter()
                .flat_map(|s| &s.tasks)
                .find(|t| t.id == 2)
                .unwrap();
            assert!(task.actions.split == SplitSupport::Unknown);
        }
    }

    #[test]
    fn screens_geometry_tasks_order_and_hidden_rules() {
        let state = ready_state();
        let view = build_view(&state, &[]);
        assert_eq!(view.screens.len(), 2);
        let edp = view.screens.iter().find(|s| s.name == "eDP-1").unwrap();
        assert_eq!((edp.x, edp.y, edp.width, edp.height), (0, 0, 1800, 1080));
        // Tiled tasks in column/tile order, floats trailing, hidden apps excluded.
        let ids: Vec<u64> = edp.tasks.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);
        assert!(edp.tasks[0].focused);
        assert!(edp.tasks[0].casting);
        assert!(edp.tasks[1].urgent);
        assert!(edp.tasks[0].actions.reorder && edp.tasks[0].actions.stack);
        assert!(edp.tasks[0].actions.cycle && edp.tasks[0].actions.maximize);
        let float = edp.tasks.last().unwrap();
        assert!(float.floating);
        assert!(!float.actions.cycle && !float.actions.stack && !float.actions.reorder);
        assert!(float.actions.maximize);
        assert!(!edp.tasks.iter().any(|t| t.id == 6 || t.id == 7));
        // Only active workspace 10 is shown, not workspace 11 or terminal 12.
        assert!(edp.tasks.iter().all(|t| t.workspace == 10));

        assert!(edp.focused);
        assert_eq!(edp.global_focus, Some(1));
        assert_eq!(edp.focus_revision, state.focus_revision);
        assert!(edp.tasks[0].actions.split == SplitSupport::Available);
        assert!(edp.tasks[1].actions.split == SplitSupport::Available);
        assert!(edp.tasks[2].actions.split == SplitSupport::Stacked);
        assert!(edp.tasks[3].actions.split == SplitSupport::Stacked);
        assert!(edp.tasks[4].actions.split == SplitSupport::Unsupported);
        let hdmi = view.screens.iter().find(|s| s.name == "HDMI-A-1").unwrap();
        assert_eq!(hdmi.tasks.len(), 1);
        assert_eq!(hdmi.tasks[0].id, 9);
        assert!(!hdmi.focused);
        assert_eq!(hdmi.global_focus, Some(1));
        assert_eq!(hdmi.focus_revision, state.focus_revision);
    }

    #[test]
    fn workspace_chooser_appears_only_with_multiple_occupied_ordinary_workspaces() {
        let mut state = ready_state();
        let view = build_view(&state, &[]);
        let edp = view.screens.iter().find(|s| s.name == "eDP-1").unwrap();
        // Workspace 10 has windows; workspace 11 has a window; terminal is excluded.
        let chooser = edp.workspace.as_ref().expect("workspace chooser expected");
        assert!(chooser.left == Action::Panel("workspaces".to_string()));
        assert_eq!(chooser.id, "workspace-eDP-1");

        // Hide the only app on workspace 11 -> only one occupied ordinary workspace.
        let view = build_view(&state, &["Other".to_string()]);
        let edp = view.screens.iter().find(|s| s.name == "eDP-1").unwrap();
        assert!(edp.workspace.is_none());

        // If F1 is focused on the terminal workspace, the usual populated
        // ordinary workspace is still displayed.
        state.apply_event(niri_ipc::Event::WorkspaceActivated {
            id: 12,
            focused: true,
        });
        state.apply_event(niri_ipc::Event::WorkspaceActiveWindowChanged {
            workspace_id: 12,
            active_window_id: Some(7),
        });
        state.apply_event(niri_ipc::Event::WindowFocusChanged { id: Some(7) });
        let view = build_view(&state, &["Other".to_string()]);
        let edp = view.screens.iter().find(|s| s.name == "eDP-1").unwrap();
        assert_eq!(edp.tasks.len(), 5);
        assert!(edp.tasks.iter().all(|t| t.workspace == 10));
        assert!(edp.workspace.is_none());
        assert!(edp.focused);
    }

    fn terminal_state(terminal_normal_apps: bool, other_populated: bool) -> NiriState {
        let mut state = NiriState {
            epoch: 4,
            ..NiriState::default()
        };
        state.apply_outputs(
            [("eDP-1".to_string(), output("eDP-1", 0, 1800))]
                .into_iter()
                .collect(),
        );
        state.apply_event(niri_ipc::Event::WorkspacesChanged {
            workspaces: vec![
                workspace(1, 1, "eDP-1", Some("terminal"), true),
                workspace(2, 2, "eDP-1", None, false),
                workspace(3, 3, "eDP-1", None, false),
            ],
        });
        let mut windows = vec![
            window(
                12,
                "niri.f1.ghostty",
                1,
                if terminal_normal_apps { 3 } else { 1 },
                1,
            ),
            window(13, "secret.app", 1, 4, 1),
        ];
        if terminal_normal_apps {
            let mut editor = window(10, "Editor", 1, 1, 1);
            editor.is_focused = true;
            windows.push(editor);
            windows.push(window(11, "Files", 1, 2, 1));
        }
        if other_populated {
            windows.push(window(20, "OtherApp", 2, 1, 1));
        }
        state.apply_event(niri_ipc::Event::WindowsChanged { windows });
        let active_id = if terminal_normal_apps { 10 } else { 12 };
        state.apply_event(niri_ipc::Event::WorkspaceActiveWindowChanged {
            workspace_id: 1,
            active_window_id: Some(active_id),
        });
        state
    }

    #[test]
    fn active_terminal_shows_its_normal_windows_instead_of_empty_reserve() {
        let mut state = terminal_state(true, false);
        let hidden = vec!["secret.app".to_string()];
        let view = build_view(&state, &hidden);
        let screen = &view.screens[0];
        let ids: Vec<u64> = screen.tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![10, 11]);
        assert!(screen.tasks.iter().all(|task| task.workspace == 1));
        assert!(
            !screen
                .tasks
                .iter()
                .any(|task| task.id == 12 || task.id == 13)
        );
        assert!(
            screen.workspace.is_none(),
            "empty reserve and F1-only entries must not trigger chooser"
        );
        assert!(screen.focused);

        // F1 focused with no populated ordinary workspace falls back to the
        // activated terminal's normal app windows.
        state.apply_event(niri_ipc::Event::WorkspaceActiveWindowChanged {
            workspace_id: 1,
            active_window_id: Some(12),
        });
        state.apply_event(niri_ipc::Event::WindowFocusChanged { id: Some(12) });
        let view = build_view(&state, &hidden);
        let ids: Vec<u64> = view.screens[0].tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![10, 11]);
        assert!(view.screens[0].workspace.is_none());
    }

    #[test]
    fn terminal_normal_apps_are_reachable_and_chooser_counts_only_populated_workspaces() {
        let mut state = terminal_state(true, true);
        let hidden = vec!["secret.app".to_string()];

        // Active terminal with normal apps + another populated workspace:
        // terminal windows shown, compact chooser offered.
        let view = build_view(&state, &hidden);
        let screen = &view.screens[0];
        let ids: Vec<u64> = screen.tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![10, 11]);
        let chooser = screen
            .workspace
            .as_ref()
            .expect("terminal normal apps + other workspace require chooser");
        assert!(chooser.text.contains("terminal (2)"));
        assert!(chooser.tooltip.contains("terminal"));

        // F1 focused with another populated ordinary workspace: show the
        // ordinary workspace, but keep terminal normal apps reachable via chooser.
        state.apply_event(niri_ipc::Event::WorkspaceActiveWindowChanged {
            workspace_id: 1,
            active_window_id: Some(12),
        });
        state.apply_event(niri_ipc::Event::WindowFocusChanged { id: Some(12) });
        let view = build_view(&state, &hidden);
        let screen = &view.screens[0];
        let ids: Vec<u64> = screen.tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![20]);
        assert!(screen.tasks.iter().all(|task| task.workspace == 2));
        assert!(screen.workspace.is_some());
        let workspace_panel = &view.panels["workspaces"];
        let panel_buttons: Vec<&Item> = workspace_panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .collect();
        let has_terminal_button = panel_buttons.iter().any(|item| item.id == "workspace-1");
        assert!(
            has_terminal_button,
            "terminal normal apps must stay reachable"
        );
        for id in [10u64, 11] {
            let button = panel_buttons
                .iter()
                .find(|item| item.id == format!("workspace-1-window-{id}"))
                .expect("visible terminal window focus action");
            match &button.left {
                Action::Send(command) => {
                    assert_eq!(command.verb, "focus");
                    assert_eq!(command.target, id.to_string());
                }
                _ => panic!("terminal app action should focus by ID"),
            }
        }
        // Applying the focus-by-ID action reveals the terminal's normal windows.
        state.apply_event(niri_ipc::Event::WorkspaceActiveWindowChanged {
            workspace_id: 1,
            active_window_id: Some(10),
        });
        state.apply_event(niri_ipc::Event::WindowFocusChanged { id: Some(10) });
        let view = build_view(&state, &hidden);
        let ids: Vec<u64> = view.screens[0].tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![10, 11]);
        assert!(view.screens[0].tasks.iter().all(|task| task.workspace == 1));
    }

    #[test]
    fn f1_focused_retains_last_usual_workspace_when_multiple_are_populated() {
        let mut state = NiriState {
            epoch: 2,
            ..NiriState::default()
        };
        state.apply_outputs(
            [("eDP-1".to_string(), output("eDP-1", 0, 1800))]
                .into_iter()
                .collect(),
        );
        state.apply_event(niri_ipc::Event::WorkspacesChanged {
            workspaces: vec![
                workspace(1, 1, "eDP-1", Some("terminal"), false),
                workspace(2, 2, "eDP-1", None, false),
                workspace(3, 3, "eDP-1", Some("usual"), true),
            ],
        });
        let mut editor = window(10, "Editor", 1, 1, 1);
        editor.is_focused = true;
        let mut windows = vec![
            editor,
            window(12, "niri.f1.ghostty", 1, 2, 1),
            window(20, "OtherApp", 2, 1, 1),
            window(30, "UsualApp", 3, 1, 1),
        ];
        windows[1].is_focused = false;
        state.apply_event(niri_ipc::Event::WindowsChanged { windows });
        state.apply_event(niri_ipc::Event::WorkspaceActivated {
            id: 1,
            focused: true,
        });
        state.apply_event(niri_ipc::Event::WorkspaceActiveWindowChanged {
            workspace_id: 1,
            active_window_id: Some(12),
        });
        state.apply_event(niri_ipc::Event::WindowFocusChanged { id: Some(12) });
        let view = build_view(&state, &[]);
        let screen = &view.screens[0];
        let ids: Vec<u64> = screen.tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![30], "usual workspace must be retained");
        assert!(screen.tasks.iter().all(|task| task.workspace == 3));
        let chooser = screen
            .workspace
            .as_ref()
            .expect("three populated workspaces");
        assert!(chooser.text.contains("usual (3)"));
        assert!(chooser.tooltip.contains("terminal"));
    }

    #[test]
    fn empty_reserve_and_f1_only_terminal_are_never_counted() {
        let mut state = terminal_state(false, true);
        // Only the other ordinary workspace has normal apps; terminal has F1 only.
        state.apply_event(niri_ipc::Event::WorkspaceActiveWindowChanged {
            workspace_id: 1,
            active_window_id: Some(12),
        });
        state.apply_event(niri_ipc::Event::WindowFocusChanged { id: Some(12) });
        let view = build_view(&state, &["secret.app".to_string()]);
        let screen = &view.screens[0];
        let ids: Vec<u64> = screen.tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![20]);
        assert!(screen.tasks.iter().all(|task| task.workspace == 2));
        assert!(
            screen.workspace.is_none(),
            "F1-only terminal and empty reserve must not count toward chooser"
        );
    }

    #[test]
    fn f1_null_f1_and_other_display_retain_output_strip_without_affecting_empty_output() {
        let mut state = NiriState {
            epoch: 6,
            ..NiriState::default()
        };
        state.apply_outputs(
            [
                ("eDP-1".to_string(), output("eDP-1", 0, 1800)),
                ("HDMI-A-1".to_string(), output("HDMI-A-1", 1800, 1920)),
            ]
            .into_iter()
            .collect(),
        );
        let mut hdmi_active = workspace(20, 1, "HDMI-A-1", None, true);
        hdmi_active.is_focused = false;
        state.apply_event(niri_ipc::Event::WorkspacesChanged {
            workspaces: vec![
                workspace(1, 1, "eDP-1", Some("terminal"), false),
                workspace(2, 2, "eDP-1", None, true),
                workspace(3, 3, "eDP-1", None, false),
                hdmi_active,
                workspace(21, 2, "HDMI-A-1", None, false),
            ],
        });
        let mut editor = window(10, "Editor", 1, 1, 1);
        editor.is_focused = false;
        let files = window(11, "Files", 1, 2, 1);
        let ghostty = window(12, "niri.f1.ghostty", 1, 3, 1);
        let mut window20 = window(20, "Window20", 2, 1, 1);
        window20.is_focused = true;
        let window30 = window(30, "Window30", 21, 1, 1);
        state.apply_event(niri_ipc::Event::WindowsChanged {
            windows: vec![editor, files, ghostty, window20, window30],
        });
        state.apply_event(niri_ipc::Event::WorkspaceActivated {
            id: 1,
            focused: true,
        });
        state.apply_event(niri_ipc::Event::WorkspaceActiveWindowChanged {
            workspace_id: 1,
            active_window_id: Some(12),
        });
        state.apply_event(niri_ipc::Event::WindowFocusChanged { id: Some(12) });
        let check = |state: &NiriState| {
            let view = build_view(state, &[]);
            let edp = view.screens.iter().find(|s| s.name == "eDP-1").unwrap();
            let ids: Vec<u64> = edp.tasks.iter().map(|task| task.id).collect();
            assert_eq!(ids, vec![20], "usual eDP-1 workspace retained");
            let hdmi = view.screens.iter().find(|s| s.name == "HDMI-A-1").unwrap();
            assert!(
                hdmi.tasks.is_empty(),
                "unrelated active empty output must stay empty"
            );
        };
        check(&state);
        state.apply_event(niri_ipc::Event::WindowFocusChanged { id: None });
        check(&state);
        state.apply_event(niri_ipc::Event::WindowFocusChanged { id: Some(12) });
        check(&state);
        state.apply_event(niri_ipc::Event::WindowFocusChanged { id: Some(30) });
        check(&state);
    }

    #[test]
    fn scratchpad_retention_requires_validated_active_window_id() {
        let mut state = terminal_state(true, true);
        let hidden = vec!["secret.app".to_string()];
        state.apply_event(niri_ipc::Event::WorkspaceActiveWindowChanged {
            workspace_id: 1,
            active_window_id: Some(99),
        });
        let view = build_view(&state, &hidden);
        let ids: Vec<u64> = view.screens[0].tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![10, 11], "active terminal normal windows shown");
        state.apply_event(niri_ipc::Event::WorkspaceActiveWindowChanged {
            workspace_id: 1,
            active_window_id: Some(10),
        });
        let view = build_view(&state, &hidden);
        let ids: Vec<u64> = view.screens[0].tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![10, 11]);
    }

    #[test]
    fn screen_rates_are_per_output_power_choices_without_bar_item() {
        let state = ready_state();
        let view = build_view(&state, &[]);
        assert_eq!(view.error, None);
        assert!(
            view.items.is_empty(),
            "obsolete refresh_rate bar item removed"
        );
        let edp = view.screens.iter().find(|s| s.name == "eDP-1").unwrap();
        let texts: Vec<&str> = edp.rates.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, vec!["60 Hz", "120 Hz"]);
        assert_eq!(edp.rates[0].id, "rate-eDP-1-60000");
        assert_eq!(edp.rates[1].id, "rate-eDP-1-120000");
        assert!(
            edp.rates[0].left
                == Action::Send(Command::new(Service::Desktop, "set-rate", "eDP-1,60000"))
        );
        assert!(
            edp.rates[1].left
                == Action::Send(Command::new(Service::Desktop, "set-rate", "eDP-1,120000"))
        );
        assert_eq!(edp.rates[0].background, Some(0x63e1a2));
        assert_eq!(edp.rates[0].foreground, Some(0x10151c));
        assert_eq!(edp.rates[1].background, None);
        assert_eq!(edp.rates[1].foreground, None);
        assert!(edp.rates[0].tooltip.contains("Active"));
        assert!(edp.rates[0].tooltip.contains("60 Hz"));
        assert!(edp.rates[0].tooltip.contains("eDP-1"));
        assert!(edp.rates[1].tooltip.contains("Set"));
        assert!(edp.rates[1].tooltip.contains("eDP-1"));

        let hdmi = view.screens.iter().find(|s| s.name == "HDMI-A-1").unwrap();
        let texts: Vec<&str> = hdmi.rates.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, vec!["60 Hz", "120 Hz"]);
        assert!(
            hdmi.rates[1].left
                == Action::Send(Command::new(
                    Service::Desktop,
                    "set-rate",
                    "HDMI-A-1,120000"
                ))
        );

        for key in ["workspaces", "display", "casts", "config", "screenshot"] {
            assert!(view.panels.contains_key(key), "missing panel {key}");
        }
        assert!(view.panels.contains_key("window-1"));
        assert!(view.panels.contains_key("window-5"));
        assert!(!view.panels.contains_key("window-6"));
        assert!(!view.panels.contains_key("window-7"));
    }

    #[test]
    fn screen_rate_choices_filter_resolution_round_fractional_and_stamp_epoch() {
        let mut state = NiriState {
            epoch: 11,
            ..NiriState::default()
        };
        let mut edp = output("eDP-1", 0, 1800);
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
        let mut hdmi = output("HDMI-A-1", 1800, 1920);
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
        state.apply_outputs(
            [("eDP-1".to_string(), edp), ("HDMI-A-1".to_string(), hdmi)]
                .into_iter()
                .collect(),
        );
        let view = build_view(&state, &[]);
        assert!(view.items.is_empty());
        let edp = view.screens.iter().find(|s| s.name == "eDP-1").unwrap();
        assert_eq!(
            edp.rates
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>(),
            vec!["60 Hz", "120 Hz"]
        );
        assert!(
            edp.rates[0].left
                == Action::Send(Command {
                    epoch: 11,
                    ..Command::new(Service::Desktop, "set-rate", "eDP-1,59940")
                })
        );
        assert!(
            edp.rates[1].left
                == Action::Send(Command {
                    epoch: 11,
                    ..Command::new(Service::Desktop, "set-rate", "eDP-1,119880")
                })
        );
        assert_eq!(edp.rates[0].background, Some(0x63e1a2));
        assert_eq!(edp.rates[1].background, None);
        assert!(!edp.rates[0].tooltip.contains("120 Hz"));
        assert!(edp.rates[1].tooltip.contains("Set eDP-1 to 120 Hz"));

        let hdmi = view.screens.iter().find(|s| s.name == "HDMI-A-1").unwrap();
        assert_eq!(
            hdmi.rates
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>(),
            vec!["60 Hz", "120 Hz"]
        );
        assert!(
            hdmi.rates[0].left
                == Action::Send(Command {
                    epoch: 11,
                    ..Command::new(Service::Desktop, "set-rate", "HDMI-A-1,59940")
                })
        );
        assert!(
            hdmi.rates[1].left
                == Action::Send(Command {
                    epoch: 11,
                    ..Command::new(Service::Desktop, "set-rate", "HDMI-A-1,119880")
                })
        );
        assert_eq!(hdmi.rates[0].background, None);
        assert_eq!(hdmi.rates[1].background, Some(0x63e1a2));
        assert!(
            hdmi.rates[1]
                .tooltip
                .contains("Active refresh rate on HDMI-A-1: 120 Hz")
        );
        assert!(hdmi.rates[0].tooltip.contains("Set HDMI-A-1 to 60 Hz"));

        // An output without a current mode offers no invented choices.
        let mut disabled = output("DP-2", 3600, 1920);
        disabled.current_mode = None;
        state.apply_outputs([("DP-2".to_string(), disabled)].into_iter().collect());
        let view = build_view(&state, &[]);
        assert!(view.screens[0].rates.is_empty());
    }

    #[test]
    fn rate_buttons_disambiguate_rounded_collisions_with_precise_fractional_hz() {
        let mut state = NiriState {
            epoch: 5,
            ..NiriState::default()
        };
        let mut edp = output("eDP-1", 0, 1800);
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
                refresh_rate: 60000,
                is_preferred: false,
            },
            Mode {
                width: 1920,
                height: 1080,
                refresh_rate: 120000,
                is_preferred: false,
            },
        ];
        edp.current_mode = Some(0);
        state.apply_outputs([("eDP-1".to_string(), edp)].into_iter().collect());
        let view = build_view(&state, &[]);
        let rates = &view.screens[0].rates;
        assert_eq!(
            rates
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>(),
            vec!["59.94 Hz", "60 Hz", "120 Hz"]
        );
        for (item, target) in rates
            .iter()
            .zip(["eDP-1,59940", "eDP-1,60000", "eDP-1,120000"])
        {
            assert!(
                item.left
                    == Action::Send(Command {
                        epoch: 5,
                        ..Command::new(Service::Desktop, "set-rate", target)
                    })
            );
        }
        assert_eq!(rates[0].background, Some(0x63e1a2));
        assert_eq!(rates[1].background, None);
        assert_eq!(rates[2].background, None);
        assert!(
            rates[0]
                .tooltip
                .contains("Active refresh rate on eDP-1: 59.94 Hz")
        );
        assert!(rates[1].tooltip.contains("Set eDP-1 to 60 Hz"));
        assert!(rates[2].tooltip.contains("Set eDP-1 to 120 Hz"));
        // 120 Hz rounds uniquely despite its distinct mHz; only the colliding
        // 60 Hz bucket uses fractional/precise labels.
        assert_eq!(rates[1].id, "rate-eDP-1-60000");
        assert_eq!(rates[2].id, "rate-eDP-1-120000");
    }

    #[test]
    fn window_menu_sizes_use_the_tiles_own_output_and_track_layout_changes() {
        let mut state = ready_state();
        state.epoch = 12;
        state.bar_height = 30;
        state.windows.get_mut(&2).unwrap().layout.tile_size = (900.0, 1050.0);
        let controls = |state: &NiriState, id: u64| {
            let key = format!("window-{id}");
            let panel = build_view_for_panel(state, &[], Some(&key));
            panel.panels[&key]
                .rows
                .iter()
                .filter_map(|row| {
                    let Row::Slider {
                        label,
                        value,
                        min,
                        max,
                        command,
                    } = row
                    else {
                        return None;
                    };
                    assert_eq!((*min, *max), (5, 100));
                    assert!(command.service == Service::Desktop);
                    assert_eq!(command.epoch, 12);
                    assert_eq!(command.target, id.to_string());
                    assert_eq!(command.value, 0);
                    Some((label.clone(), command.verb.clone(), *value))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            controls(&state, 2),
            [
                ("Width".into(), "width-step".into(), 50),
                ("Height".into(), "height-step".into(), 100)
            ]
        );
        let mut layout = state.windows[&2].layout.clone();
        layout.tile_size = (810.0, 525.0);
        state.apply_event(niri_ipc::Event::WindowLayoutsChanged {
            changes: vec![(2, layout)],
        });
        assert_eq!(controls(&state, 2)[0].2, 45);
        assert_eq!(controls(&state, 2)[1].2, 50);
        assert!(controls(&state, 5).is_empty());
        state.outputs.remove("eDP-1");
        assert_eq!(state.tile_dimensions(&state.windows[&2]), None);
    }

    #[test]
    fn window_menu_has_all_actions_and_disables_unsupported_items() {
        let mut state = ready_state();
        state.config_failed = true;
        state.overview_open = true;
        let view = build_view_for_panel(&state, &[], Some("window-2"));
        let panel = &view.panels["window-2"];
        let buttons: Vec<&Item> = panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .collect();
        let targets: Vec<&Item> = buttons
            .iter()
            .copied()
            .filter(|item| !matches!(item.left, Action::None))
            .collect();
        let find_action = |verb: &str, target: &str| {
            targets.iter().any(|item| match &item.left {
                Action::Send(command) => {
                    command.service == Service::Desktop
                        && command.verb == verb
                        && command.target == target
                }
                _ => false,
            })
        };
        for global in [
            "scratchpad",
            "overview",
            "screenshot-ui",
            "screenshot-screen",
            "reload-config",
            "undo",
        ] {
            assert!(
                !find_action(global, ""),
                "unexpected global action {global}"
            );
        }
        for verb in [
            "focus",
            "close",
            "maximize",
            "cycle",
            "float",
            "center",
            "tab",
            "split",
            "screenshot-window",
            "cast-window",
        ] {
            assert!(find_action(verb, "2"), "missing {verb} for window 2");
        }
        for verb in ["move-before", "move-after", "stack"] {
            assert!(
                find_action(verb, "2,1"),
                "missing {verb} paired with focused window"
            );
        }
        let split = buttons
            .iter()
            .find(|item| item.id == "window-2-split")
            .unwrap();
        match &split.left {
            Action::Send(command) => {
                assert_eq!(command.verb, "split");
                assert_eq!(command.target, "2");
                assert_eq!(command.input, "1");
            }
            _ => panic!("split action should be enabled"),
        }
        for (id, verb, target) in [
            ("window-2-move-before", "move-before", "2,1"),
            ("window-2-move-after", "move-after", "2,1"),
            ("window-2-stack", "stack", "2,1"),
            ("window-2-move-left", "move-left", "2"),
            ("window-2-tab", "tab", "2"),
        ] {
            let item = buttons.iter().find(|item| item.id == id).unwrap();
            match &item.left {
                Action::Send(command) => {
                    assert_eq!(command.verb, verb);
                    assert_eq!(command.target, target);
                    assert_eq!(command.input, "1");
                }
                _ => panic!("{id} should carry expected focus input"),
            }
        }
        // Window 2 is not stacked, so detach is disabled with an explanation.
        let detach = buttons
            .iter()
            .find(|item| item.id == "window-2-detach")
            .unwrap();
        assert!(detach.left == Action::None);
        assert!(!detach.tooltip.is_empty());

        // Stacked sibling 3 can detach; floating 5 disables cycle and tab.
        let view3 = build_view_for_panel(&state, &[], Some("window-3"));
        let stack_panel = &view3.panels["window-3"];
        let stack_buttons: Vec<&Item> = stack_panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .collect();
        let detach = stack_buttons
            .iter()
            .find(|item| item.id == "window-3-detach")
            .unwrap();
        assert!(
            detach.left
                == Action::Send(Command {
                    input: "1".to_string(),
                    ..Command::new(Service::Desktop, "detach", "3")
                })
        );

        let view5 = build_view_for_panel(&state, &[], Some("window-5"));
        let float_panel = &view5.panels["window-5"];
        let float_buttons: Vec<&Item> = float_panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .collect();
        for suffix in ["cycle", "tab", "detach", "split"] {
            let item = float_buttons
                .iter()
                .find(|item| item.id == format!("window-5-{suffix}"))
                .unwrap();
            assert!(
                item.left == Action::None,
                "floating {suffix} should be disabled"
            );
        }
    }

    #[test]
    fn config_error_actions_and_share_controls_are_exposed() {
        let mut state = ready_state();
        state.apply_event(niri_ipc::Event::ConfigLoaded { failed: true });
        state.apply_event(niri_ipc::Event::OverviewOpenedOrClosed { is_open: true });
        let view = build_view(&state, &[]);
        assert_eq!(view.error.as_deref(), Some("Niri config failed to load"));
        let config = &view.panels["config"];
        assert!(matches!(&config.rows[0], Row::Text(text) if text.contains("failed")));
        let reload = match &config.rows[1] {
            Row::Buttons(items) => items[0].clone(),
            _ => panic!("expected buttons"),
        };
        assert!(reload.left == Action::Send(Command::new(Service::Desktop, "reload-config", "")));

        let casts = &view.panels["casts"];
        let cast_buttons: Vec<&Item> = casts
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(cast_buttons.iter().any(|item| {
            item.left == Action::Send(Command::new(Service::Desktop, "stop-cast", "500"))
        }));
        assert!(cast_buttons.iter().any(|item| {
            item.left == Action::Send(Command::new(Service::Desktop, "clear-cast", ""))
        }));

        // Workspace panel offers overview, screenshot, config and undo.
        let workspaces = &view.panels["workspaces"];
        let texts: Vec<String> = workspaces
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => {
                    Some(items.iter().map(|i| i.text.clone()).collect::<Vec<_>>())
                }
                _ => None,
            })
            .flatten()
            .collect();
        assert!(texts.iter().any(|text| text.contains("overview")));
        assert!(!texts.iter().any(|text| text == "Scratchpad"));
        assert!(texts.iter().any(|text| text.contains("Screenshot")));
    }

    #[test]
    fn waiting_for_snapshots_keeps_tasks_empty_but_rate_available() {
        let mut state = NiriState::default();
        state.apply_outputs(
            [("eDP-1".to_string(), output("eDP-1", 0, 1800))]
                .into_iter()
                .collect(),
        );
        state.apply_event(niri_ipc::Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, "eDP-1", None, true)],
        });
        // Windows snapshot not received yet.
        let view = build_view(&state, &[]);
        assert_eq!(view.screens.len(), 1);
        assert!(view.screens[0].tasks.is_empty());
        assert!(view.items.is_empty());
        assert_eq!(
            view.screens[0]
                .rates
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>(),
            vec!["60 Hz", "120 Hz"]
        );
        state.apply_event(niri_ipc::Event::WindowsChanged {
            windows: vec![window(1, "Editor", 10, 1, 1)],
        });
        let view = build_view(&state, &[]);
        assert_eq!(view.screens[0].tasks.len(), 1);
    }
    #[test]
    fn view_stamps_epoch_and_uses_lightweight_window_placeholders() {
        let state = NiriState {
            epoch: 7,
            connected: true,
            ..ready_state()
        };
        let view = build_view_for_panel(&state, &[], None);
        assert_eq!(view.screens[0].epoch, 7);
        assert!(view.items.is_empty());
        // The fixture's outputs map sorts HDMI-A-1 before eDP-1; select the
        // named output so the expected target matches its own connector.
        let edp = view.screens.iter().find(|s| s.name == "eDP-1").unwrap();
        assert_eq!(edp.epoch, 7);
        assert!(
            edp.rates[0].left
                == Action::Send(Command {
                    epoch: 7,
                    ..Command::new(Service::Desktop, "set-rate", "eDP-1,60000")
                })
        );
        let placeholder = &view.panels["window-2"];
        assert!(placeholder.rows.is_empty());
        let selected = build_view_for_panel(&state, &[], Some("window-2"));
        assert!(!selected.panels["window-2"].rows.is_empty());
        assert!(selected.panels["window-3"].rows.is_empty());
        let focus_button = selected.panels["window-2"]
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .find(|item| item.id == "window-2-focus")
            .unwrap();
        assert!(
            focus_button.left
                == Action::Send(Command {
                    epoch: 7,
                    ..Command::new(Service::Desktop, "focus", "2")
                })
        );
    }

    #[test]
    fn many_tasks_build_lightweight_screens_and_single_selected_menu() {
        let mut state = NiriState {
            epoch: 3,
            ..NiriState::default()
        };
        state.apply_outputs(
            [("eDP-1".to_string(), output("eDP-1", 0, 1800))]
                .into_iter()
                .collect(),
        );
        state.apply_event(niri_ipc::Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, "eDP-1", None, true)],
        });
        let mut windows = Vec::new();
        for id in 1..=600u64 {
            let mut w = window(id, "app", 10, id as usize, 1);
            w.is_focused = id == 1;
            windows.push(w);
        }
        state.apply_event(niri_ipc::Event::WindowsChanged { windows });
        let view = build_view_for_panel(&state, &[], Some("window-1"));
        assert_eq!(view.screens[0].tasks.len(), 600);
        assert_eq!(view.screens[0].epoch, 3);
        assert!(!view.panels["window-1"].rows.is_empty());
        for id in 2..=600u64 {
            assert!(view.panels[&format!("window-{id}")].rows.is_empty());
        }
        let lightweight = build_view(&state, &[]);
        assert!(lightweight.panels["window-1"].rows.is_empty());
    }
    #[test]
    fn hidden_siblings_count_for_task_stacked_and_split_menu_disabled() {
        let mut state = NiriState {
            epoch: 2,
            ..NiriState::default()
        };
        state.apply_outputs(
            [("eDP-1".to_string(), output("eDP-1", 0, 1800))]
                .into_iter()
                .collect(),
        );
        state.apply_event(niri_ipc::Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, "eDP-1", None, true)],
        });
        let mut visible_one = window(1, "visible", 10, 1, 1);
        visible_one.is_focused = true;
        let hidden_two = window(2, "hidden.app", 10, 1, 2);
        let visible_three = window(3, "visible", 10, 2, 1);
        state.apply_event(niri_ipc::Event::WindowsChanged {
            windows: vec![visible_one, hidden_two, visible_three],
        });
        let hidden = vec!["hidden.app".to_string()];
        let view = build_view_for_panel(&state, &hidden, Some("window-3"));
        let tasks = &view.screens[0].tasks;
        assert_eq!(tasks.len(), 2);
        assert!(
            tasks
                .iter()
                .find(|task| task.id == 1)
                .unwrap()
                .actions
                .split
                == SplitSupport::Stacked
        );
        assert!(
            tasks
                .iter()
                .find(|task| task.id == 3)
                .unwrap()
                .actions
                .split
                == SplitSupport::Available
        );
        assert_eq!(view.screens[0].global_focus, Some(1));
        let split3 = view.panels["window-3"]
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .find(|item| item.id == "window-3-split")
            .unwrap();
        assert!(split3.left == Action::None);
        assert!(split3.tooltip.contains("Detach"));

        // Focus a separate non-stacked window, then select the stacked target.
        state.windows.get_mut(&1).unwrap().is_focused = false;
        state.windows.get_mut(&3).unwrap().is_focused = true;
        let view1 = build_view_for_panel(&state, &hidden, Some("window-1"));
        let split1 = view1.panels["window-1"]
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .find(|item| item.id == "window-1-split")
            .unwrap();
        assert!(split1.left == Action::None);
        assert!(split1.tooltip.contains("stacked") || split1.tooltip.contains("Detach"));

        // A focused hidden window is still reported as global_focus everywhere.
        for window in state.windows.values_mut() {
            window.is_focused = false;
        }
        let mut ghostty = window(7, "niri.f1.ghostty", 10, 3, 1);
        ghostty.is_focused = true;
        state.apply_event(niri_ipc::Event::WindowsChanged {
            windows: state.windows.values().cloned().chain([ghostty]).collect(),
        });
        let view = build_view_for_panel(&state, &hidden, None);
        assert_eq!(view.screens.len(), 1);
        assert_eq!(view.screens[0].global_focus, Some(7));
        assert!(!view.screens[0].tasks.iter().any(|task| task.id == 7));
    }

    #[test]
    fn presentation_focus_uses_active_window_when_layer_has_focus() {
        let mut state = NiriState {
            epoch: 1,
            ..NiriState::default()
        };
        state.apply_outputs(
            [
                ("eDP-1".to_string(), output("eDP-1", 0, 1800)),
                ("HDMI-A-1".to_string(), output("HDMI-A-1", 1800, 1920)),
            ]
            .into_iter()
            .collect(),
        );
        state.apply_event(niri_ipc::Event::WorkspacesChanged {
            workspaces: vec![
                workspace(10, 1, "eDP-1", None, true),
                workspace(20, 1, "HDMI-A-1", None, false),
            ],
        });
        // No actual focused window (layer popup holds keyboard focus).
        let one = window(1, "Editor", 10, 1, 1);
        let two = window(2, "Files", 10, 2, 1);
        state.apply_event(niri_ipc::Event::WindowsChanged {
            windows: vec![one, two],
        });
        state.workspaces.get_mut(&10).unwrap().active_window_id = Some(2);
        let view = build_view_for_panel(&state, &[], Some("window-1"));
        for screen in &view.screens {
            assert_eq!(screen.global_focus, Some(2));
        }
        let split = view.panels["window-1"]
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .find(|item| item.id == "window-1-split")
            .unwrap();
        match &split.left {
            Action::Send(command) => {
                assert_eq!(command.verb, "split");
                assert_eq!(command.target, "1");
                assert_eq!(command.input, "2");
            }
            _ => panic!("presentation fallback focus should enable split"),
        }
        // Mismatched workspace active_window_id is ignored.
        state.workspaces.get_mut(&10).unwrap().active_window_id = Some(99);
        let view = build_view_for_panel(&state, &[], None);
        assert_eq!(view.screens[0].global_focus, None);
        state.workspaces.get_mut(&10).unwrap().active_window_id = Some(2);
        state.windows.get_mut(&2).unwrap().workspace_id = Some(20);
        let view = build_view_for_panel(&state, &[], None);
        assert_eq!(view.screens[0].global_focus, None);
    }

    #[test]
    fn two_thousand_stacked_tasks_share_column_data_and_build_fast() {
        let mut state = NiriState {
            epoch: 5,
            ..NiriState::default()
        };
        state.apply_outputs(
            [("eDP-1".to_string(), output("eDP-1", 0, 1800))]
                .into_iter()
                .collect(),
        );
        state.apply_event(niri_ipc::Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, "eDP-1", None, true)],
        });
        let mut windows = Vec::new();
        for id in 1..=2000u64 {
            let mut w = window(id, "app", 10, 1, id as usize);
            w.is_focused = id == 1;
            windows.push(w);
        }
        state.apply_event(niri_ipc::Event::WindowsChanged { windows });
        let view = build_view_for_panel(&state, &[], Some("window-1"));
        assert_eq!(view.screens[0].tasks.len(), 2000);
        assert!(
            view.screens[0]
                .tasks
                .iter()
                .all(|task| task.actions.split == SplitSupport::Stacked)
        );
        assert_eq!(view.screens[0].global_focus, Some(1));
        assert!(!view.panels["window-1"].rows.is_empty());
        assert!(view.panels["window-2"].rows.is_empty());
    }
}
