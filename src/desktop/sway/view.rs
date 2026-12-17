//! Builds the Desktop view from a Sway container tree snapshot.

use super::tree::{Layout, Output, Window, Workspace};
use crate::model::{
    Action, Command, Item, Panel, Row, Screen, Service, SplitSupport, Task, TaskActions, View,
};
use std::collections::{BTreeMap, BTreeSet};

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn cmd(epoch: u64, verb: &str, target: impl Into<String>) -> Command {
    let mut command = Command::new(Service::Desktop, verb, target);
    command.epoch = epoch;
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

fn rate_buttons(epoch: u64, output: &Output) -> Vec<Item> {
    let Some(current) = output.current_mode else {
        return Vec::new();
    };
    let rates: BTreeSet<u32> = output
        .modes
        .iter()
        .filter(|mode| {
            mode.refresh != 0 && mode.width == current.width && mode.height == current.height
        })
        .map(|mode| mode.refresh)
        .collect();
    super::super::rates::buttons(epoch, &output.name, current.refresh, &Vec::from_iter(rates))
}

fn workspace_label(workspace: &Workspace) -> String {
    if workspace.name.is_empty() {
        workspace.id.to_string()
    } else {
        workspace.name.clone()
    }
}

fn workspaces_on_output<'a>(layout: &'a Layout, output_name: &str) -> Vec<&'a Workspace> {
    layout
        .workspaces
        .iter()
        .filter(|workspace| workspace.output == output_name)
        .collect()
}

fn current_workspace<'a>(layout: &'a Layout, output: &Output) -> Option<&'a Workspace> {
    let name = output.current_workspace.as_deref()?;
    layout
        .workspaces
        .iter()
        .find(|workspace| workspace.output == output.name && workspace.name == name)
}

fn is_hidden(window: &Window, hidden: &[String]) -> bool {
    hidden.iter().any(|app| app == &window.app_id)
}

fn task_from_window(window: &Window, focused: Option<u64>) -> Task {
    let tiled = !window.floating;
    let can_split = tiled && !window.fullscreen;
    Task {
        id: window.id,
        title: truncate(&window.title, 512),
        app_id: truncate(&window.app_id, 256),
        workspace: window.workspace,
        actions: TaskActions {
            // Even in a vertical-only split, let the worker recheck whether
            // a silent focus-parent command turned the click into a focus.
            cycle: tiled,
            maximize: true,
            reorder: can_split,
            stack: can_split,
            split: if can_split {
                SplitSupport::Available
            } else {
                SplitSupport::Unsupported
            },
        },
        focused: focused == Some(window.id),
        urgent: window.urgent,
        casting: false,
        floating: window.floating,
        in_view: None,
        group: window.group,
    }
}

fn workspace_chooser(output: &Output, displayed: &Workspace, on_output: &[&Workspace]) -> Item {
    let label = workspace_label(displayed);
    let mut tooltip = format!("Workspaces on {}", output.name);
    for workspace in on_output {
        let marker = if workspace.id == displayed.id {
            "• "
        } else {
            "  "
        };
        tooltip.push_str(&format!("\n{marker}{}", workspace_label(workspace)));
    }
    Item {
        id: format!("workspace-{}", output.name),
        text: format!("{label} ({})", on_output.len()),
        tooltip,
        left: Action::Panel("workspaces".to_string()),
        ..Default::default()
    }
}

fn build_workspaces_panel(layout: &Layout, hidden: &[String], epoch: u64) -> Panel {
    let mut rows = Vec::new();
    if layout.outputs.is_empty() {
        rows.push(Row::Text("No outputs".to_string()));
    }
    for output in &layout.outputs {
        rows.push(Row::Heading(output.name.clone()));
        let workspaces = workspaces_on_output(layout, &output.name);
        if workspaces.is_empty() {
            rows.push(Row::Text("No workspaces".to_string()));
            continue;
        }
        let current = current_workspace(layout, output);
        let buttons = workspaces
            .into_iter()
            .map(|workspace| {
                let label = workspace_label(workspace);
                let active = current.is_some_and(|current| current.id == workspace.id);
                let text = if active {
                    format!("• {label}")
                } else {
                    label.clone()
                };
                let count = layout
                    .windows
                    .iter()
                    .filter(|window| window.workspace == workspace.id && !is_hidden(window, hidden))
                    .count();
                Item {
                    id: format!("workspace-{}", workspace.id),
                    text,
                    tooltip: format!("Switch to {label} ({count} windows)"),
                    left: Action::Send(cmd(epoch, "workspace", workspace.id.to_string())),
                    ..Default::default()
                }
            })
            .collect();
        rows.push(Row::Buttons(buttons));
    }
    Panel {
        title: "Workspaces".to_string(),
        radio: None,
        rows,
    }
}

fn window_percent(extent: u32, available: u32) -> i32 {
    ((100.0 * f64::from(extent) / f64::from(available)).round() as i32).clamp(5, 100)
}

fn split_partner<'a>(
    layout: &'a Layout,
    window: &Window,
    hidden: &[String],
    all: bool,
) -> Result<&'a Window, &'static str> {
    if window.floating {
        return Err("Floating windows cannot be split");
    }
    if window.fullscreen {
        return Err("Fullscreen windows cannot be split");
    }
    let Some(focused_id) = layout.presentation_focus() else {
        return Err("No focused window to split with");
    };
    if focused_id == window.id {
        return Err("Choose another window to split with");
    }
    let Some(focused) = layout.window(focused_id) else {
        return Err("No focused window to split with");
    };
    if focused.floating {
        return Err("The focused window is floating");
    }
    if focused.fullscreen {
        return Err("The focused window is fullscreen");
    }
    if focused.workspace != window.workspace && !all {
        return Err("Both windows must be on the same workspace");
    }
    if all
        && (!focused.eligible(hidden)
            || !focused.visible
            || layout.workspace(focused.workspace).map(|w| &w.output)
                != layout.workspace(window.workspace).map(|w| &w.output))
    {
        return Err("Choose a visible tile on the same output");
    }
    if is_hidden(focused, hidden) || !layout.on_screen(focused) {
        return Err("The focused window is not visible");
    }
    Ok(focused)
}

fn build_window_panel(
    layout: &Layout,
    window_id: u64,
    hidden: &[String],
    epoch: u64,
    all: bool,
) -> Option<Panel> {
    let window = layout.window(window_id)?;
    let id_text = window_id.to_string();
    let title = if window.title.is_empty() {
        format!("Window {window_id}")
    } else {
        truncate(&window.title, 128)
    };

    let mut meta = Vec::new();
    if !window.app_id.is_empty() {
        meta.push(truncate(&window.app_id, 64));
    }
    if window.floating {
        meta.push("Floating".to_string());
    }
    if window.fullscreen {
        meta.push("Fullscreen".to_string());
    }
    if window.urgent {
        meta.push("Urgent".to_string());
    }

    let mut rows = vec![Row::Heading(title), Row::Text(meta.join(" · "))];
    rows.push(Row::Buttons(vec![
        cmd_button(
            format!("window-{window_id}-focus"),
            "Focus",
            Some(cmd(epoch, "focus", &id_text)),
            "Focus this window",
        ),
        cmd_button(
            format!("window-{window_id}-close"),
            "Close",
            Some(cmd(epoch, "close", &id_text)),
            "Close this window",
        ),
    ]));

    if !window.fullscreen
        && layout.on_screen(window)
        && let Some(workspace) = layout.workspace(window.workspace)
        && workspace.rect.width > 0
        && workspace.rect.height > 0
        && window.rect.width > 0
        && window.rect.height > 0
    {
        let width = window_percent(window.rect.width, workspace.rect.width);
        let height = window_percent(window.rect.height, workspace.rect.height);
        for (label, verb, value, enabled) in [
            ("Width", "width-step", width, window.resize.width),
            ("Height", "height-step", height, window.resize.height),
        ] {
            if !enabled {
                continue;
            }
            rows.push(Row::Slider {
                label: label.to_string(),
                value,
                min: 5,
                max: 100,
                command: cmd(epoch, verb, &id_text),
            });
        }
    }

    rows.push(Row::Buttons(vec![
        cmd_button(
            format!("window-{window_id}-float"),
            "Float",
            Some(cmd(epoch, "float", &id_text)),
            "Toggle floating",
        ),
        cmd_button(
            format!("window-{window_id}-maximize"),
            "Fullscreen",
            Some(cmd(epoch, "maximize", &id_text)),
            "Toggle fullscreen",
        ),
    ]));

    let (focused, split_tooltip) = match split_partner(layout, window, hidden, all) {
        Ok(focused) => (Some(focused.id), "Split the focused window and this window"),
        Err(reason) => (None, reason),
    };
    let split_button = |suffix: &str, text: &str, verb: &str, tooltip: String| {
        let command = focused.map(|focused_id| {
            let mut command = cmd(epoch, verb, &id_text);
            command.input = focused_id.to_string();
            command
        });
        cmd_button(
            format!("window-{window_id}-{suffix}"),
            text,
            command,
            tooltip,
        )
    };
    rows.push(Row::Buttons(vec![
        split_button(
            "split-right",
            "Split right",
            "split-right",
            format!("{split_tooltip} to the right"),
        ),
        split_button(
            "split-below",
            "Split below",
            "split-below",
            format!("{split_tooltip} below"),
        ),
    ]));

    if all
        && layout.presentation_focus() == Some(window_id)
        && !window.fullscreen
        && !window.floating
    {
        rows.push(Row::Buttons(
            ["alone", "beside", "below"]
                .into_iter()
                .map(|place| {
                    let mut launch = cmd(epoch, &format!("open-{place}"), "terminal");
                    launch.input = id_text.clone();
                    cmd_button(
                        format!("window-{window_id}-open-{place}"),
                        format!("Open {place}"),
                        Some(launch),
                        format!("Open a new terminal {place}"),
                    )
                })
                .collect(),
        ));
    }
    if all && super::exec::can_separate(layout, window) {
        rows.push(Row::Buttons(vec![cmd_button(
            format!("window-{window_id}-separate"),
            "Separate",
            Some(cmd(epoch, "separate", &id_text)),
            "Move to a workspace of its own and follow it",
        )]));
    }
    Some(Panel {
        title: format!("Window {window_id}"),
        radio: None,
        rows,
    })
}

pub(super) fn build(
    layout: &Layout,
    settings: &crate::model::Settings,
    epoch: u64,
    focus_revision: u64,
) -> crate::model::View {
    let hidden = &settings.config.hidden_apps;
    let all = settings.config.sway.workspace_layouts();
    let mut members = BTreeMap::<u64, usize>::new();
    if all {
        // Count every tile before filtering. A hidden sibling still owns space.
        for w in &layout.windows {
            if !w.floating && !w.scratchpad {
                *members.entry(w.workspace).or_default() += 1;
            }
        }
    }
    let mut screens = Vec::with_capacity(layout.outputs.len());
    let mut task_ids = BTreeSet::new();
    for output in &layout.outputs {
        let current = current_workspace(layout, output);
        let on_output = workspaces_on_output(layout, &output.name);
        let spaces: BTreeSet<_> = on_output.iter().map(|ws| ws.id).collect();
        // The tree already visits workspaces and leaves in display order.
        let tasks: Vec<_> = layout
            .windows
            .iter()
            .filter(|w| {
                if all {
                    spaces.contains(&w.workspace) && w.eligible(hidden)
                } else {
                    current.is_some_and(|ws| ws.id == w.workspace) && !is_hidden(w, hidden)
                }
            })
            .map(|w| {
                let mut task = task_from_window(w, layout.presentation_focus());
                if all {
                    let here = current.is_some_and(|ws| ws.id == w.workspace);
                    task.in_view = Some(here && w.visible);
                    task.group = (!w.floating && members[&w.workspace] > 1).then_some(w.workspace);
                    if task.actions.split == SplitSupport::Available {
                        task.actions.split = SplitSupport::AcrossWorkspaces;
                    }
                    task.actions.cycle = false;
                    task.actions.maximize = false;
                    task.actions.reorder &= here;
                    task.actions.stack &= here;
                }
                task
            })
            .collect();
        for task in &tasks {
            task_ids.insert(task.id);
        }
        let workspace = current.filter(|_| !all).and_then(|displayed| {
            (on_output.len() > 1).then(|| workspace_chooser(output, displayed, &on_output))
        });
        screens.push(Screen {
            focused: output.focused,
            global_focus: layout.presentation_focus(),
            focus_revision,
            epoch,
            name: output.name.clone(),
            x: output.rect.x,
            y: output.rect.y,
            width: output.rect.width,
            height: output.rect.height,
            tasks,
            workspace,
            rates: rate_buttons(epoch, output),
        });
    }

    let mut panels = BTreeMap::new();
    panels.insert(
        "workspaces".to_string(),
        build_workspaces_panel(layout, hidden, epoch),
    );
    let selected = settings.panel.as_deref();
    for id in task_ids {
        let key = format!("window-{id}");
        let panel = if selected == Some(key.as_str()) {
            build_window_panel(layout, id, hidden, epoch, all)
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
        items: BTreeMap::new(),
        panels,
        screens,
        ..View::default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tree::{Mode, Rect};
    use super::*;
    use crate::model::{Config, Settings};
    use std::sync::Arc;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn output(name: &str, rect: Rect, focused: bool, current: Option<&str>) -> Output {
        Output {
            name: name.into(),
            rect,
            current_workspace: current.map(str::to_string),
            current_mode: Some(Mode {
                width: 1920,
                height: 1080,
                refresh: 60000,
            }),
            modes: vec![
                Mode {
                    width: 1920,
                    height: 1080,
                    refresh: 60000,
                },
                Mode {
                    width: 1920,
                    height: 1080,
                    refresh: 120000,
                },
            ],
            active: true,
            focused,
        }
    }

    fn workspace(id: u64, name: &str, output: &str, rect: Rect) -> Workspace {
        Workspace {
            id,
            name: name.into(),
            output: output.into(),
            rect,
            ..Default::default()
        }
    }

    fn window(id: u64, app_id: &str, workspace: u64, rect: Rect) -> Window {
        Window {
            id,
            workspace,
            title: format!("Title {id}"),
            resize: super::super::tree::ResizeAxes {
                width: true,
                height: true,
            },
            app_id: app_id.into(),
            rect,
            ..Default::default()
        }
    }

    fn layout(
        outputs: Vec<Output>,
        workspaces: Vec<Workspace>,
        windows: Vec<Window>,
        focused: Option<u64>,
    ) -> Layout {
        Layout {
            outputs,
            workspaces,
            windows,
            focused,
            ..Default::default()
        }
    }

    fn settings(panel: Option<&str>, hidden: &[&str]) -> Settings {
        Settings {
            config: Arc::new(Config {
                hidden_apps: hidden.iter().map(|app| app.to_string()).collect(),
                ..Default::default()
            }),
            panel: panel.map(str::to_string),
            ..Default::default()
        }
    }

    fn buttons(panel: &Panel) -> Vec<&Item> {
        panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    #[test]
    fn workspace_selection_tracks_live_membership_and_keeps_outputs_separate() {
        let r = rect(0, 0, 1200, 800);
        let mut state = layout(
            vec![
                output("DP", r, true, Some("1")),
                output("HDMI", r, false, Some("3")),
            ],
            vec![
                workspace(10, "1", "DP", r),
                workspace(20, "2", "DP", r),
                workspace(30, "3", "HDMI", r),
            ],
            vec![
                window(1, "a", 10, r),
                window(2, "hidden", 10, r),
                window(3, "c", 20, r),
                window(4, "floater", 20, r),
                window(5, "sway.f1.ghostty", 10, r),
                window(6, "scratch", 10, r),
                window(7, "a", 30, r),
            ],
            Some(1),
        );
        state.windows[0].visible = true;
        state.windows[3].floating = true;
        state.windows[5].scratchpad = true;
        let mut settings = settings(Some("window-3"), &["hidden"]);
        Arc::make_mut(&mut settings.config).sway.layout_mode = crate::model::LayoutMode::Manual;
        let view = build(&state, &settings, 42, 7);
        let screen = &view.screens[0];
        assert!(screen.workspace.is_none());
        assert_eq!(
            screen
                .tasks
                .iter()
                .map(|t| (t.id, t.group, t.in_view))
                .collect::<Vec<_>>(),
            [
                (1, Some(10), Some(true)),
                (3, None, Some(false)),
                (4, None, Some(false))
            ]
        );
        assert!(
            screen
                .tasks
                .iter()
                .all(|t| !t.actions.cycle && !t.actions.maximize)
        );
        assert_eq!(view.screens[1].tasks[0].id, 7);
        assert!(!view.panels["window-3"].rows.is_empty());
        assert!(!view.panels.contains_key("window-5"));
        for id in [2, 5, 6, 99] {
            assert_eq!(state.selection(id, &settings.config.hidden_apps), None);
        }
        state.windows[2].x11_id = Some(321);
        state.windows[3].transient_for = Some(321);
        state.workspaces[1].active_window = Some(4);
        assert_eq!(state.selection(3, &[]), Some(4));
        state.windows[2].workspace = 30;
        assert_eq!(state.selection(3, &[]), Some(3));
        let moved = build(&state, &settings, 42, 7);
        assert!(!moved.screens[0].tasks.iter().any(|t| t.id == 3));
        assert_eq!(moved.screens[1].tasks.len(), 2);
    }

    #[test]
    fn multiple_outputs_include_empty_screens_and_current_workspace_tasks() {
        let edp = output("eDP-1", rect(0, 0, 1800, 1125), true, Some("1"));
        let hdmi = output("HDMI-A-1", rect(1800, 0, 1920, 1080), false, Some("empty"));
        let ws_rect = rect(0, 30, 1800, 1095);
        let mut floating = window(3, "float", 10, rect(0, 30, 800, 600));
        floating.floating = true;
        let layout = layout(
            vec![edp, hdmi],
            vec![
                workspace(10, "1", "eDP-1", ws_rect),
                workspace(11, "2", "eDP-1", ws_rect),
                workspace(20, "empty", "HDMI-A-1", rect(1800, 30, 1920, 1050)),
            ],
            vec![
                window(1, "Editor", 10, rect(0, 30, 900, 1095)),
                window(2, "Browser", 10, rect(900, 30, 900, 1095)),
                window(4, "Tabbed", 10, rect(0, 30, 900, 1095)),
                floating,
                window(5, "Other", 11, rect(0, 30, 1800, 1095)),
            ],
            Some(1),
        );
        let view = build(&layout, &settings(None, &[]), 7, 4);
        assert!(view.items.is_empty());
        assert_eq!(view.screens.len(), 2);

        let edp = view.screens.iter().find(|s| s.name == "eDP-1").unwrap();
        assert_eq!((edp.x, edp.y, edp.width, edp.height), (0, 0, 1800, 1125));
        assert!(edp.focused);
        assert_eq!(edp.global_focus, Some(1));
        assert_eq!(edp.epoch, 7);
        assert_eq!(edp.focus_revision, 4);
        let ids: Vec<u64> = edp.tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![1, 2, 4, 3]);
        assert!(edp.tasks[0].focused);
        assert!(edp.tasks.iter().all(|task| task.workspace == 10));
        assert!(edp.tasks.last().unwrap().floating);
        assert!(edp.workspace.is_some());

        let hdmi = view.screens.iter().find(|s| s.name == "HDMI-A-1").unwrap();
        assert_eq!(
            (hdmi.x, hdmi.y, hdmi.width, hdmi.height),
            (1800, 0, 1920, 1080)
        );
        assert!(!hdmi.focused);
        assert_eq!(hdmi.global_focus, Some(1));
        assert_eq!(hdmi.epoch, 7);
        assert_eq!(hdmi.focus_revision, 4);
        assert!(hdmi.tasks.is_empty());
        assert!(hdmi.workspace.is_none());
        assert_eq!(
            hdmi.rates
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>(),
            vec!["60 Hz", "120 Hz"]
        );

        for id in [1, 2, 3, 4] {
            assert!(view.panels.contains_key(&format!("window-{id}")));
            assert!(view.panels[&format!("window-{id}")].rows.is_empty());
        }
        assert!(!view.panels.contains_key("window-5"));
    }

    #[test]
    fn hidden_apps_and_inactive_workspace_windows_are_excluded() {
        let ws_rect = rect(0, 30, 1920, 1050);
        let layout = layout(
            vec![output("DP-1", rect(0, 0, 1920, 1080), true, Some("1"))],
            vec![
                workspace(1, "1", "DP-1", ws_rect),
                workspace(2, "2", "DP-1", ws_rect),
            ],
            vec![
                window(10, "Editor", 1, rect(0, 30, 960, 1050)),
                window(11, "Secret", 1, rect(960, 30, 960, 1050)),
                window(12, "Secret2", 1, rect(0, 30, 960, 525)),
                window(13, "Other", 2, rect(0, 30, 1920, 1050)),
            ],
            Some(10),
        );
        let view = build(&layout, &settings(None, &["Secret"]), 3, 1);
        let ids: Vec<u64> = view.screens[0].tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, vec![10, 12]);
        assert!(view.panels.contains_key("window-10"));
        assert!(view.panels.contains_key("window-12"));
        assert!(!view.panels.contains_key("window-11"));
        assert!(!view.panels.contains_key("window-13"));
        assert!(view.screens[0].workspace.is_some());
    }

    #[test]
    fn task_actions_match_sway_capabilities() {
        let r = rect(0, 0, 1920, 1080);
        let mut floating = window(2, "Float", 1, r);
        floating.floating = true;
        let mut fullscreen = window(3, "Full", 1, r);
        fullscreen.fullscreen = true;
        let mut floating_fullscreen = window(4, "FloatFull", 1, r);
        floating_fullscreen.floating = true;
        floating_fullscreen.fullscreen = true;
        let layout = layout(
            vec![output("DP-1", r, true, Some("1"))],
            vec![workspace(1, "1", "DP-1", r)],
            vec![
                window(1, "Tile", 1, r),
                floating,
                fullscreen,
                floating_fullscreen,
            ],
            Some(1),
        );
        let view = build(&layout, &settings(None, &[]), 1, 1);
        let tasks = &view.screens[0].tasks;
        let task = |id: u64| tasks.iter().find(|task| task.id == id).unwrap();
        assert!(
            task(1).actions
                == TaskActions {
                    cycle: true,
                    maximize: true,
                    reorder: true,
                    stack: true,
                    split: SplitSupport::Available,
                }
        );
        assert!(
            task(2).actions
                == TaskActions {
                    cycle: false,
                    maximize: true,
                    reorder: false,
                    stack: false,
                    split: SplitSupport::Unsupported,
                }
        );
        assert!(
            task(3).actions
                == TaskActions {
                    cycle: true,
                    maximize: true,
                    reorder: false,
                    stack: false,
                    split: SplitSupport::Unsupported,
                }
        );
        assert!(
            task(4).actions
                == TaskActions {
                    cycle: false,
                    maximize: true,
                    reorder: false,
                    stack: false,
                    split: SplitSupport::Unsupported,
                }
        );
        assert!(task(2).floating);
        assert!(!task(3).floating);
        assert!(!task(3).casting);
    }

    #[test]
    fn workspace_chooser_opens_panel_targeting_workspace_ids_with_epoch() {
        let r = rect(0, 0, 1920, 1080);
        let layout = layout(
            vec![output("DP-1", r, true, Some("1"))],
            vec![
                workspace(10, "1", "DP-1", r),
                workspace(11, "2:web", "DP-1", r),
            ],
            vec![window(1, "Editor", 10, r)],
            Some(1),
        );
        let view = build(&layout, &settings(None, &[]), 9, 2);
        let chooser = view.screens[0].workspace.as_ref().unwrap();
        assert_eq!(chooser.id, "workspace-DP-1");
        assert!(chooser.left == Action::Panel("workspaces".to_string()));
        assert_eq!(chooser.text, "1 (2)");
        assert!(chooser.tooltip.contains("• 1"));
        assert!(chooser.tooltip.contains("2:web"));

        let items = buttons(&view.panels["workspaces"]);
        let find = |id: &str| items.iter().find(|item| item.id == id).unwrap();
        assert_eq!(find("workspace-10").text, "• 1");
        assert_eq!(find("workspace-11").text, "2:web");
        for (id, target) in [("workspace-10", "10"), ("workspace-11", "11")] {
            match &find(id).left {
                Action::Send(command) => {
                    assert_eq!(command.service, Service::Desktop);
                    assert_eq!(command.verb, "workspace");
                    assert_eq!(command.target, target);
                    assert_eq!(command.epoch, 9);
                }
                _ => panic!("workspace button should send a command"),
            }
        }

        let mut single = layout.clone();
        single.workspaces.truncate(1);
        let view = build(&single, &settings(None, &[]), 9, 2);
        assert!(view.screens[0].workspace.is_none());
    }

    #[test]
    fn window_menu_groups_actions_steppers_and_split_with_focused_input() {
        let ws_rect = rect(0, 30, 1920, 1000);
        let layout = layout(
            vec![output("DP-1", rect(0, 0, 1920, 1080), true, Some("1"))],
            vec![workspace(1, "1", "DP-1", ws_rect)],
            vec![
                window(1, "Focused", 1, rect(0, 30, 960, 1000)),
                window(2, "Partner", 1, rect(0, 30, 480, 250)),
            ],
            Some(1),
        );
        let view = build(&layout, &settings(Some("window-2"), &[]), 13, 5);
        let panel = &view.panels["window-2"];
        assert_eq!(panel.title, "Window 2");
        let items = buttons(panel);
        let find = |id: &str| {
            items
                .iter()
                .find(|item| item.id == id)
                .unwrap_or_else(|| panic!("missing {id}"))
        };
        for (id, verb) in [
            ("window-2-focus", "focus"),
            ("window-2-close", "close"),
            ("window-2-float", "float"),
            ("window-2-maximize", "maximize"),
        ] {
            match &find(id).left {
                Action::Send(command) => {
                    assert_eq!(command.service, Service::Desktop);
                    assert_eq!(command.verb, verb);
                    assert_eq!(command.target, "2");
                    assert_eq!(command.epoch, 13);
                    assert_eq!(command.input, "");
                }
                _ => panic!("{id} should send a command"),
            }
        }

        let sliders: Vec<_> = panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Slider {
                    label,
                    value,
                    min,
                    max,
                    command,
                } => Some((label.clone(), *value, *min, *max, command.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(sliders.len(), 2);
        assert_eq!(
            (
                sliders[0].0.as_str(),
                sliders[0].1,
                sliders[0].2,
                sliders[0].3
            ),
            ("Width", 25, 5, 100)
        );
        assert_eq!((sliders[1].0.as_str(), sliders[1].1), ("Height", 25));
        assert_eq!(sliders[0].4.verb, "width-step");
        assert_eq!(sliders[1].4.verb, "height-step");
        for slider in &sliders {
            assert_eq!(slider.4.service, Service::Desktop);
            assert_eq!(slider.4.target, "2");
            assert_eq!(slider.4.epoch, 13);
            assert_eq!(slider.4.value, 0);
        }

        for verb in ["split-right", "split-below"] {
            let item = find(&format!("window-2-{verb}"));
            match &item.left {
                Action::Send(command) => {
                    assert_eq!(command.service, Service::Desktop);
                    assert_eq!(command.verb, verb);
                    assert_eq!(command.target, "2");
                    assert_eq!(command.input, "1");
                    assert_eq!(command.epoch, 13);
                }
                _ => panic!("{verb} should be enabled"),
            }
        }
        assert!(view.panels["window-1"].rows.is_empty());
    }

    #[test]
    fn split_menu_requires_visible_tiled_focused_peer_on_same_workspace() {
        let r = rect(0, 0, 1920, 1080);
        let ws_rect = rect(0, 30, 1920, 1050);
        let mut floating = window(4, "Float", 1, rect(0, 30, 600, 400));
        floating.floating = true;
        let mut fullscreen = window(5, "Full", 1, r);
        fullscreen.fullscreen = true;
        let layout = layout(
            vec![output("DP-1", r, true, Some("1"))],
            vec![
                workspace(1, "1", "DP-1", ws_rect),
                workspace(2, "2", "DP-1", ws_rect),
            ],
            vec![
                window(1, "Focused", 1, rect(0, 30, 960, 1050)),
                window(2, "Partner", 1, rect(960, 30, 960, 1050)),
                window(3, "Other", 2, rect(0, 30, 1920, 1050)),
                floating,
                fullscreen,
            ],
            Some(1),
        );
        let split_enabled = |layout: &Layout, id: u64, hidden: &[&str]| -> Vec<bool> {
            let key = format!("window-{id}");
            let view = build(layout, &settings(Some(&key), hidden), 2, 1);
            let items = buttons(&view.panels[&key]);
            ["split-right", "split-below"]
                .iter()
                .map(|verb| {
                    let item = items
                        .iter()
                        .find(|item| item.id == format!("window-{id}-{verb}"))
                        .unwrap();
                    match &item.left {
                        Action::Send(command) => {
                            assert_eq!(command.verb, *verb);
                            assert_eq!(command.target, id.to_string());
                            assert_eq!(command.input, layout.focused.unwrap().to_string());
                            true
                        }
                        Action::None => {
                            assert!(!item.tooltip.is_empty());
                            false
                        }
                        _ => panic!("unexpected split action"),
                    }
                })
                .collect()
        };

        assert_eq!(split_enabled(&layout, 2, &[]), vec![true, true]);
        let mut self_focused = layout.clone();
        self_focused.focused = Some(2);
        assert_eq!(split_enabled(&self_focused, 2, &[]), vec![false, false]);
        let mut floating_focused = layout.clone();
        floating_focused.focused = Some(4);
        assert_eq!(split_enabled(&floating_focused, 2, &[]), vec![false, false]);
        let mut other_workspace = layout.clone();
        other_workspace.focused = Some(3);
        assert_eq!(split_enabled(&other_workspace, 2, &[]), vec![false, false]);
        assert_eq!(split_enabled(&layout, 4, &[]), vec![false, false]);
        assert_eq!(split_enabled(&layout, 5, &[]), vec![false, false]);
        assert_eq!(split_enabled(&layout, 2, &["Focused"]), vec![false, false]);

        let hidden = build(&layout, &settings(Some("window-2"), &["Focused"]), 2, 1);
        assert_eq!(hidden.screens[0].global_focus, Some(1));
        assert!(!hidden.screens[0].tasks.iter().any(|task| task.id == 1));
        assert!(
            hidden.panels["window-5"].rows.is_empty(),
            "only the selected shown window gets a full menu"
        );
    }

    #[test]
    fn rates_list_exact_modes_at_current_resolution_and_disambiguate_rounded_hz() {
        let r = rect(0, 0, 1920, 1080);
        let mut dp = output("DP-1", r, true, Some("1"));
        dp.current_mode = Some(Mode {
            width: 1920,
            height: 1080,
            refresh: 59940,
        });
        dp.modes = vec![
            Mode {
                width: 1920,
                height: 1080,
                refresh: 59940,
            },
            Mode {
                width: 1920,
                height: 1080,
                refresh: 60000,
            },
            Mode {
                width: 1920,
                height: 1080,
                refresh: 120000,
            },
            Mode {
                width: 1280,
                height: 720,
                refresh: 90000,
            },
            Mode {
                width: 1920,
                height: 1080,
                refresh: 0,
            },
            Mode {
                width: 1920,
                height: 1080,
                refresh: 60000,
            },
        ];
        let layout = layout(vec![dp], vec![workspace(1, "1", "DP-1", r)], vec![], None);
        let view = build(&layout, &settings(None, &[]), 5, 3);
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
            .zip(["DP-1,59940", "DP-1,60000", "DP-1,120000"])
        {
            match &item.left {
                Action::Send(command) => {
                    assert_eq!(command.service, Service::Desktop);
                    assert_eq!(command.verb, "set-rate");
                    assert_eq!(command.target, target);
                    assert_eq!(command.epoch, 5);
                }
                _ => panic!("rate should send a command"),
            }
        }
        assert_eq!(rates[0].background, Some(0x63e1a2));
        assert_eq!(rates[0].foreground, Some(0x10151c));
        assert_eq!(rates[1].background, None);
        assert_eq!(rates[2].background, None);
        assert!(
            rates[0]
                .tooltip
                .contains("Active refresh rate on DP-1: 59.94 Hz")
        );
        assert!(rates[1].tooltip.contains("Set DP-1 to 60 Hz"));
        assert_eq!(rates[0].id, "rate-DP-1-59940");
        assert_eq!(rates[1].id, "rate-DP-1-60000");

        let mut disabled = output("DP-2", rect(1920, 0, 1920, 1080), false, None);
        disabled.current_mode = None;
        disabled.modes.clear();
        let disabled_layout = self::layout(vec![disabled], vec![], vec![], None);
        let view = build(&disabled_layout, &settings(None, &[]), 5, 3);
        assert!(view.screens[0].rates.is_empty());
    }

    #[test]
    fn tasks_preserve_raw_group_ids_without_reordering() {
        let ws_rect = rect(0, 30, 1920, 1050);
        let mut outer = window(1, "Outer", 1, ws_rect);
        outer.group = Some(40);
        let mut nested = window(2, "Nested", 1, ws_rect);
        nested.group = Some(50);
        let mut sibling = window(3, "Sibling", 1, ws_rect);
        sibling.group = Some(40);
        let mut floating = window(4, "Float", 1, ws_rect);
        floating.floating = true;
        let layout = layout(
            vec![output("DP-1", rect(0, 0, 1920, 1080), true, Some("1"))],
            vec![workspace(1, "1", "DP-1", ws_rect)],
            vec![outer, nested, sibling, floating],
            Some(1),
        );
        let view = build(&layout, &settings(None, &[]), 1, 1);
        let groups: Vec<_> = view.screens[0]
            .tasks
            .iter()
            .map(|task| (task.id, task.group))
            .collect();
        assert_eq!(
            groups,
            [(1, Some(40)), (2, Some(50)), (3, Some(40)), (4, None)]
        );
    }

    #[test]
    fn fullscreen_menu_omits_steppers_and_floating_percent_clamps_to_controls() {
        let r = rect(0, 0, 1920, 1080);
        let ws_rect = rect(0, 30, 1920, 1000);
        let mut floating = window(2, "Float", 1, rect(0, 30, 3840, 2500));
        floating.floating = true;
        let mut fullscreen = window(1, "Full", 1, r);
        fullscreen.fullscreen = true;
        let layout = layout(
            vec![output("DP-1", r, true, Some("1"))],
            vec![workspace(1, "1", "DP-1", ws_rect)],
            vec![fullscreen, floating],
            Some(1),
        );
        let sliders = |id: u64| {
            let key = format!("window-{id}");
            let view = build(&layout, &settings(Some(&key), &[]), 2, 1);
            view.panels[&key]
                .rows
                .iter()
                .filter_map(|row| match row {
                    Row::Slider { label, value, .. } => Some((label.clone(), *value)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(sliders(1).is_empty());
        assert_eq!(
            sliders(2),
            vec![("Width".to_string(), 100), ("Height".to_string(), 100)]
        );
    }
}
