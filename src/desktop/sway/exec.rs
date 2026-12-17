//! Pure Sway command planning against one tree snapshot.

use super::tree::{Layout, Window};
use crate::model::{Command, Config, Service};

fn parse_id(text: &str) -> Option<u64> {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    trimmed.parse().ok()
}

fn parse_pair(text: &str) -> Option<(u64, u64)> {
    let (left, right) = text.split_once(',')?;
    Some((parse_id(left)?, parse_id(right)?))
}

fn valid_connector(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Both windows must be tiled, visible on their output, and on one workspace.
fn layout_pair(layout: &Layout, first: u64, second: u64) -> Option<(&Window, &Window)> {
    if first == second {
        return None;
    }
    let first_window = layout.window(first)?;
    let second_window = layout.window(second)?;
    if first_window.workspace != second_window.workspace
        || first_window.floating
        || second_window.floating
        || first_window.fullscreen
        || second_window.fullscreen
        || !layout.on_screen(first_window)
        || !layout.on_screen(second_window)
    {
        return None;
    }
    Some((first_window, second_window))
}

/// A private Sway mark that does not collide with any existing mark.
fn free_mark(layout: &Layout, anchor: u64, partner: u64) -> String {
    let base = format!("_oniniri_{anchor}_{partner}");
    if !layout.marks.contains(&base) {
        return base;
    }
    let mut suffix = 2u64;
    loop {
        let candidate = format!("{base}_{suffix}");
        if !layout.marks.contains(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Split `anchor` horizontally/vertically and move `partner` after it.
pub(super) fn split_command(layout: &Layout, anchor: u64, partner: u64, vertical: bool) -> String {
    let mark = free_mark(layout, anchor, partner);
    let direction = if vertical { "splitv" } else { "splith" };
    format!(
        "[con_id={anchor}] {direction}, mark --add {mark}; \
         [con_id={partner}] move container to mark {mark}; \
         [con_id={anchor}] unmark {mark}"
    )
}

/// Move `source` immediately after `dest`, preserving `source`'s subtree.
fn move_after_command(layout: &Layout, source: u64, dest: u64) -> String {
    let mark = free_mark(layout, source, dest);
    format!(
        "[con_id={dest}] mark --add {mark}; \
         [con_id={source}] move container to mark {mark}; \
         [con_id={dest}] unmark {mark}"
    )
}

/// Move `source` immediately before `dest`: move it after, then swap places.
fn move_before_command(layout: &Layout, source: u64, dest: u64) -> String {
    let mark = free_mark(layout, source, dest);
    format!(
        "[con_id={dest}] mark --add {mark}; \
         [con_id={source}] move container to mark {mark}; \
         [con_id={dest}] unmark {mark}; \
         [con_id={source}] swap container with con_id {dest}"
    )
}

fn resize_command(id: u64, dimension: &str, pixels: u64) -> String {
    format!("[con_id={id}] resize set {dimension} {pixels} px")
}

fn resize_step(layout: &Layout, window: &Window, height: bool, delta: i32) -> Option<String> {
    if window.fullscreen
        || !(if height {
            window.resize.height
        } else {
            window.resize.width
        })
        || !layout.on_screen(window)
        || window.rect.width == 0
        || window.rect.height == 0
        || !matches!(delta, -5 | 5)
    {
        return None;
    }
    let workspace = layout.workspace(window.workspace)?;
    if workspace.rect.width == 0 || workspace.rect.height == 0 {
        return None;
    }
    let (span, current, dimension) = if height {
        (
            u64::from(workspace.rect.height),
            u64::from(window.rect.height),
            "height",
        )
    } else {
        (
            u64::from(workspace.rect.width),
            u64::from(window.rect.width),
            "width",
        )
    };
    let percent = (current * 100 + span / 2) / span;
    let next = (percent as i64 + i64::from(delta)).clamp(5, 100) as u64;
    let pixels = ((span * next + 50) / 100).max(1);
    Some(resize_command(window.id, dimension, pixels))
}

fn cycle_command(layout: &Layout, command: &Command) -> Option<String> {
    let target = command.target.trim();
    let id = if target.is_empty() {
        layout.focused?
    } else {
        parse_id(target)?
    };
    let window = layout.window(id)?;
    if window.floating || !layout.on_screen(window) {
        return None;
    }
    // A parent can be selected silently (in particular by swaymsg) between
    // the last snapshot and a focused-button click. Make it a focus click.
    if layout.focused.is_none() {
        return Some(format!("[con_id={id}] focus"));
    }
    if !window.resize.width {
        return window
            .fullscreen
            .then(|| format!("[con_id={id}] fullscreen disable"));
    }
    let workspace = layout.workspace(window.workspace)?;
    let width = u64::from(workspace.rect.width);
    if width == 0 {
        return None;
    }
    let half = (width / 2).max(1);
    let third = (width / 3).max(1);
    if window.fullscreen {
        // Wide/fullscreen cycles back to half.
        return Some(format!(
            "[con_id={id}] fullscreen disable; {}",
            resize_command(id, "width", half)
        ));
    }
    let current = u64::from(window.rect.width);
    if current * 100 >= width * 75 {
        Some(resize_command(id, "width", half))
    } else if current * 100 > width * 42 {
        Some(resize_command(id, "width", third))
    } else {
        // A full-width resize would leave no space for sibling containers.
        Some(format!("[con_id={id}] fullscreen enable"))
    }
}

fn split_neighbor(layout: &Layout, next: bool) -> Option<String> {
    let focused_id = layout.focused?;
    let focused = layout.window(focused_id)?;
    if focused.floating || focused.fullscreen || !layout.on_screen(focused) {
        return None;
    }
    let workspace = focused.workspace;
    let ids: Vec<u64> = layout
        .windows
        .iter()
        .filter(|window| {
            window.workspace == workspace
                && !window.floating
                && !window.fullscreen
                && layout.on_screen(window)
        })
        .map(|window| window.id)
        .collect();
    let index = ids.iter().position(|id| *id == focused_id)?;
    let (anchor, partner) = if next {
        (*ids.get(index)?, *ids.get(index + 1)?)
    } else {
        (*ids.get(index.checked_sub(1)?)?, *ids.get(index)?)
    };
    layout_pair(layout, anchor, partner)?;
    Some(split_command(layout, anchor, partner, false))
}

fn split_with_partner(layout: &Layout, command: &Command, vertical: bool) -> Option<String> {
    let partner = parse_id(&command.target)?;
    let anchor = if command.input.trim().is_empty() {
        if command.verb == "split" {
            layout.focused?
        } else {
            return None;
        }
    } else {
        let input = parse_id(&command.input)?;
        if layout.focused != Some(input) {
            return None;
        }
        input
    };
    layout_pair(layout, anchor, partner)?;
    Some(split_command(layout, anchor, partner, vertical))
}

fn workspace_command(layout: &Layout, target: &str) -> Option<String> {
    let id = parse_id(target)?;
    let workspace = layout.workspace(id)?;
    if let Some(active) = workspace.active_window
        && layout
            .window(active)
            .is_some_and(|window| window.workspace == workspace.id)
    {
        return Some(format!("[con_id={active}] focus"));
    }
    if let Some(window) = layout
        .windows
        .iter()
        .find(|window| window.workspace == workspace.id)
    {
        return Some(format!("[con_id={}] focus", window.id));
    }
    let output = layout.outputs.iter().find(|output| {
        output.active
            && output.name == workspace.output
            && output.current_workspace.as_deref() == Some(workspace.name.as_str())
    })?;
    if !valid_connector(&output.name) {
        return None;
    }
    Some(format!("focus output {}", output.name))
}

fn set_rate_command(layout: &Layout, target: &str) -> Option<String> {
    let (connector, rate) = target.rsplit_once(',')?;
    let connector = connector.trim();
    if !valid_connector(connector) {
        return None;
    }
    let mhz = u32::try_from(parse_id(rate)?).ok()?;
    if mhz == 0 {
        return None;
    }
    let output = layout
        .outputs
        .iter()
        .find(|output| output.name == connector)?;
    let current = output.current_mode?;
    if !output.modes.iter().any(|mode| {
        mode.width == current.width && mode.height == current.height && mode.refresh == mhz
    }) {
        return None;
    }
    Some(format!(
        "output {} mode {}x{}@{}.{:03}Hz",
        output.name,
        current.width,
        current.height,
        mhz / 1000,
        mhz % 1000
    ))
}

/// Sway resolves "workspace number N" to a named workspace with that
/// numeric prefix too. Include every output, even empty workspaces.
pub(super) fn free_workspace(layout: &Layout, reserved: &[u32]) -> Option<u32> {
    let mut used: std::collections::BTreeSet<_> = reserved.iter().copied().collect();
    for ws in &layout.workspaces {
        let prefix = ws.name.split(|c: char| !c.is_ascii_digit()).next()?;
        if let Ok(number) = prefix.parse::<u32>() {
            used.insert(number);
        }
    }
    (1..=i32::MAX as u32).find(|n| !used.contains(n))
}

pub(super) fn can_separate(layout: &Layout, w: &Window) -> bool {
    !w.floating
        && !w.fullscreen
        && !w.scratchpad
        && layout.on_screen(w)
        && layout.windows.iter().any(|other| {
            other.workspace == w.workspace
                && other.id != w.id
                && !other.floating
                && !other.scratchpad
        })
}

pub(super) fn move_alone(id: u64, number: u32, follow: bool) -> String {
    // Sway creates a numbered workspace on the seat's current output.
    // Select the leaf on its own display first for an explicit separation.
    // Keep the criteria through the move so a missing leaf does nothing.
    if follow {
        format!("[con_id={id}] focus, move container to workspace number {number}, focus")
    } else {
        format!("[con_id={id}] move container to workspace number {number}")
    }
}

pub(super) fn plan_configured(layout: &Layout, cmd: &Command, config: &Config) -> Option<String> {
    if !config.sway.workspace_layouts() || cmd.service != Service::Desktop {
        return plan(layout, cmd);
    }
    match cmd.verb.as_str() {
        "separate" => {
            let w = layout.window(parse_id(&cmd.target)?)?;
            if !w.eligible(&config.hidden_apps) || !can_separate(layout, w) {
                return None;
            }
            Some(move_alone(
                w.id,
                free_workspace(layout, &config.sway.reserved_workspaces)?,
                true,
            ))
        }
        "split" | "split-right" | "split-below" => {
            let anchor = layout.window(layout.focused?)?;
            let partner = layout.window(parse_id(&cmd.target)?)?;
            if (cmd.verb != "split" || !cmd.input.is_empty()) && parse_id(&cmd.input)? != anchor.id
            {
                return None;
            }
            if !anchor.visible
                || !layout.on_screen(anchor)
                || !anchor.eligible(&config.hidden_apps)
                || !partner.eligible(&config.hidden_apps)
                || layout.workspace(anchor.workspace)?.output
                    != layout.workspace(partner.workspace)?.output
                || anchor.id == partner.id
                || anchor.floating
                || anchor.fullscreen
                || partner.floating
                || partner.fullscreen
            {
                return None;
            }
            Some(split_command(
                layout,
                anchor.id,
                partner.id,
                cmd.verb == "split-below",
            ))
        }
        _ => plan(layout, cmd),
    }
}

pub(super) fn plan(layout: &Layout, command: &Command) -> Option<String> {
    if command.service != Service::Desktop {
        return None;
    }
    let target = command.target.trim();
    match command.verb.as_str() {
        "focus" => {
            let id = parse_id(target)?;
            layout.window(id)?;
            Some(format!("[con_id={id}] focus"))
        }
        "close" => {
            let id = parse_id(target)?;
            layout.window(id)?;
            Some(format!("[con_id={id}] kill"))
        }
        "float" => {
            let id = parse_id(target)?;
            layout.window(id)?;
            Some(format!("[con_id={id}] floating toggle"))
        }
        "maximize" => {
            let id = parse_id(target)?;
            layout.window(id)?;
            Some(format!("[con_id={id}] fullscreen toggle"))
        }
        "width-step" | "height-step" => {
            let id = parse_id(target)?;
            let window = layout.window(id)?;
            resize_step(layout, window, command.verb == "height-step", command.value)
        }
        "cycle" => cycle_command(layout, command),
        "split" | "split-right" | "split-below" => {
            split_with_partner(layout, command, command.verb == "split-below")
        }
        "split-next" => split_neighbor(layout, true),
        "split-previous" => split_neighbor(layout, false),
        "stack" => {
            let (source, dest) = parse_pair(target)?;
            layout_pair(layout, source, dest)?;
            Some(split_command(layout, dest, source, true))
        }
        "move-before" => {
            let (source, dest) = parse_pair(target)?;
            layout_pair(layout, source, dest)?;
            Some(move_before_command(layout, source, dest))
        }
        "move-after" => {
            let (source, dest) = parse_pair(target)?;
            layout_pair(layout, source, dest)?;
            Some(move_after_command(layout, source, dest))
        }
        "workspace" => workspace_command(layout, target),
        "set-rate" => set_rate_command(layout, target),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tree::{Mode, Output, Rect, Workspace};
    use super::*;
    use std::collections::BTreeSet;

    fn rect(width: u32, height: u32) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    fn win(id: u64, workspace: u64, width: u32, height: u32) -> Window {
        Window {
            id,
            workspace,
            group: None,
            title: String::new(),
            app_id: String::new(),
            rect: rect(width, height),
            floating: false,
            urgent: false,
            fullscreen: false,
            resize: super::super::tree::ResizeAxes {
                width: true,
                height: true,
            },
            ..Default::default()
        }
    }

    fn cmd(verb: &str, target: &str) -> Command {
        Command::new(Service::Desktop, verb, target)
    }

    fn with_input(verb: &str, target: &str, input: &str) -> Command {
        let mut command = cmd(verb, target);
        command.input = input.into();
        command
    }

    fn layout() -> Layout {
        let output = Output {
            name: "DP-1".into(),
            rect: rect(1920, 1080),
            current_workspace: Some("1".into()),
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
                    refresh: 59940,
                },
                Mode {
                    width: 1920,
                    height: 1080,
                    refresh: 119880,
                },
                Mode {
                    width: 1280,
                    height: 720,
                    refresh: 90000,
                },
            ],
            active: true,
            focused: true,
        };
        let hdmi = Output {
            name: "HDMI-A-1".into(),
            rect: rect(1920, 1080),
            current_workspace: Some("empty".into()),
            current_mode: None,
            modes: Vec::new(),
            active: true,
            focused: false,
        };
        let mut floating = win(4, 10, 300, 300);
        floating.floating = true;
        let mut fullscreen = win(5, 10, 1000, 800);
        fullscreen.fullscreen = true;
        Layout {
            outputs: vec![output, hdmi],
            workspaces: vec![
                Workspace {
                    id: 10,
                    name: "1".into(),
                    output: "DP-1".into(),
                    active_window: Some(2),
                    rect: rect(1000, 800),
                },
                Workspace {
                    id: 20,
                    name: "2".into(),
                    output: "DP-1".into(),
                    active_window: Some(7),
                    rect: rect(1000, 800),
                },
                Workspace {
                    id: 30,
                    name: "empty".into(),
                    output: "HDMI-A-1".into(),
                    active_window: None,
                    rect: rect(1000, 800),
                },
                Workspace {
                    id: 40,
                    name: "hidden".into(),
                    output: "DP-1".into(),
                    active_window: None,
                    rect: rect(1000, 800),
                },
            ],
            windows: vec![
                win(1, 10, 800, 800),
                win(2, 10, 500, 400),
                win(3, 10, 300, 300),
                floating,
                fullscreen,
                win(6, 20, 500, 400),
                win(7, 20, 300, 300),
            ],
            focused: Some(1),
            layer_fallback: None,
            marks: BTreeSet::from(["user".to_string()]),
        }
    }

    #[test]
    fn separating_from_an_inactive_output_selects_the_owner_before_allocating() {
        let mut l = layout();
        l.focused = None;
        l.outputs[0].focused = false;
        l.outputs[1].focused = true;
        let mut config = Config::default();
        config.sway.layout_mode = crate::model::LayoutMode::Solo;
        assert_eq!(
            plan_configured(&l, &cmd("separate", "1"), &config).as_deref(),
            Some("[con_id=1] focus, move container to workspace number 3, focus")
        );
        assert_eq!(
            move_alone(1, 3, false),
            "[con_id=1] move container to workspace number 3"
        );
    }

    #[test]
    fn join_uses_fresh_anchor_and_separate_never_evicts_a_workspace() {
        let mut l = layout();
        let mut config = Config::default();
        l.windows[0].visible = true;
        let join = with_input("split-below", "6", "1");
        assert!(plan_configured(&l, &join, &config).is_none());
        config.sway.layout_mode = crate::model::LayoutMode::Manual;
        let action = plan_configured(&l, &join, &config).unwrap();
        assert!(
            action.contains("[con_id=1] splitv") && action.contains("[con_id=6] move container")
        );
        l.focused = Some(2);
        assert!(plan_configured(&l, &join, &config).is_none());
        l.focused = Some(1);
        l.windows[5].workspace = 30;
        assert!(plan_configured(&l, &join, &config).is_none());
        l.workspaces[2].name = "3:docs".into();
        config.sway.reserved_workspaces = vec![2, 4];
        assert_eq!(
            plan_configured(&l, &cmd("separate", "1"), &config).unwrap(),
            move_alone(1, 5, true)
        );
        l.windows.retain(|w| w.id == 1 || w.floating);
        assert!(plan_configured(&l, &cmd("separate", "1"), &config).is_none());
    }

    #[test]
    fn basic_window_commands_validate_ids_and_verbs() {
        let layout = layout();
        assert_eq!(
            plan(&layout, &cmd("focus", "2")).as_deref(),
            Some("[con_id=2] focus")
        );
        assert_eq!(
            plan(&layout, &cmd("close", "2")).as_deref(),
            Some("[con_id=2] kill")
        );
        assert_eq!(
            plan(&layout, &cmd("float", "2")).as_deref(),
            Some("[con_id=2] floating toggle")
        );
        assert_eq!(
            plan(&layout, &cmd("maximize", "2")).as_deref(),
            Some("[con_id=2] fullscreen toggle")
        );
        for bad in ["", "abc", "2; kill", "99", "2,3", "-1"] {
            for verb in ["focus", "close", "float", "maximize"] {
                assert!(plan(&layout, &cmd(verb, bad)).is_none(), "{verb} {bad}");
            }
        }
        for verb in ["undo", "overview", "rate", "scratchpad", "bogus"] {
            assert!(plan(&layout, &cmd(verb, "1")).is_none(), "{verb}");
        }
        assert!(plan(&layout, &Command::new(Service::Audio, "focus", "1")).is_none());
    }

    #[test]
    fn resize_steps_use_workspace_dimensions_and_clamp() {
        let mut layout = layout();
        assert_eq!(
            plan(&layout, &cmd("width-step", "2").value(5)).as_deref(),
            Some("[con_id=2] resize set width 550 px")
        );
        assert_eq!(
            plan(&layout, &cmd("width-step", "2").value(-5)).as_deref(),
            Some("[con_id=2] resize set width 450 px")
        );
        assert_eq!(
            plan(&layout, &cmd("height-step", "2").value(5)).as_deref(),
            Some("[con_id=2] resize set height 440 px")
        );
        assert_eq!(
            plan(&layout, &cmd("height-step", "2").value(-5)).as_deref(),
            Some("[con_id=2] resize set height 360 px")
        );
        layout.windows[2].rect.width = 50;
        assert_eq!(
            plan(&layout, &cmd("width-step", "3").value(-5)).as_deref(),
            Some("[con_id=3] resize set width 50 px")
        );
        layout.windows[0].rect.width = 1000;
        assert_eq!(
            plan(&layout, &cmd("width-step", "1").value(5)).as_deref(),
            Some("[con_id=1] resize set width 1000 px")
        );
        assert!(plan(&layout, &cmd("width-step", "2").value(0)).is_none());
        assert!(plan(&layout, &cmd("width-step", "2").value(10)).is_none());
        assert!(plan(&layout, &cmd("width-step", "5").value(5)).is_none());
        assert!(plan(&layout, &cmd("width-step", "6").value(5)).is_none());
        assert!(plan(&layout, &cmd("width-step", "99").value(5)).is_none());
        assert!(plan(&layout, &cmd("height-step", "abc").value(5)).is_none());
        layout.windows[1].rect.width = 0;
        assert!(plan(&layout, &cmd("width-step", "2").value(5)).is_none());
        layout.windows[1].rect.width = 500;
        layout.workspaces[0].rect.width = 0;
        assert!(plan(&layout, &cmd("width-step", "2").value(5)).is_none());
        assert!(plan(&layout, &cmd("height-step", "2").value(5)).is_none());
    }

    #[test]
    fn cycle_uses_width_bands_and_optional_target() {
        let mut layout = layout();
        assert_eq!(
            plan(&layout, &cmd("cycle", "")).as_deref(),
            Some("[con_id=1] resize set width 500 px")
        );
        assert_eq!(
            plan(&layout, &cmd("cycle", "2")).as_deref(),
            Some("[con_id=2] resize set width 333 px")
        );
        assert_eq!(
            plan(&layout, &cmd("cycle", "3")).as_deref(),
            Some("[con_id=3] fullscreen enable")
        );
        layout.windows[1].rect.width = 750;
        assert_eq!(
            plan(&layout, &cmd("cycle", "2")).as_deref(),
            Some("[con_id=2] resize set width 500 px")
        );
        layout.windows[1].rect.width = 421;
        assert_eq!(
            plan(&layout, &cmd("cycle", "2")).as_deref(),
            Some("[con_id=2] resize set width 333 px")
        );
        layout.windows[1].rect.width = 420;
        assert_eq!(
            plan(&layout, &cmd("cycle", "2")).as_deref(),
            Some("[con_id=2] fullscreen enable")
        );
        assert!(plan(&layout, &cmd("cycle", "4")).is_none());
        assert_eq!(
            plan(&layout, &cmd("cycle", "5")).as_deref(),
            Some("[con_id=5] fullscreen disable; [con_id=5] resize set width 500 px")
        );
        assert!(plan(&layout, &cmd("cycle", "99")).is_none());
        assert!(plan(&layout, &cmd("cycle", "abc")).is_none());
        layout.focused = None;
        assert!(plan(&layout, &cmd("cycle", "")).is_none());
    }

    #[test]
    fn split_pairs_require_focus_input_and_keep_anchor_first() {
        let layout = layout();
        let right = "[con_id=1] splith, mark --add _oniniri_1_2; \
                     [con_id=2] move container to mark _oniniri_1_2; \
                     [con_id=1] unmark _oniniri_1_2";
        assert_eq!(
            plan(&layout, &with_input("split-right", "2", "1")).as_deref(),
            Some(right)
        );
        assert_eq!(
            plan(&layout, &with_input("split", "2", "1")).as_deref(),
            Some(right)
        );
        assert_eq!(
            plan(&layout, &with_input("split", "2", "")).as_deref(),
            Some(right)
        );
        assert_eq!(
            plan(&layout, &with_input("split-below", "2", "1")).as_deref(),
            Some(
                "[con_id=1] splitv, mark --add _oniniri_1_2; \
                 [con_id=2] move container to mark _oniniri_1_2; \
                 [con_id=1] unmark _oniniri_1_2"
            )
        );
        assert!(plan(&layout, &with_input("split-right", "2", "")).is_none());
        assert!(plan(&layout, &with_input("split-right", "2", "3")).is_none());
        assert!(plan(&layout, &with_input("split-right", "2", "abc")).is_none());
        assert!(plan(&layout, &with_input("split-right", "1", "1")).is_none());
        assert!(plan(&layout, &with_input("split-right", "abc", "1")).is_none());
        assert!(plan(&layout, &with_input("split-right", "99", "1")).is_none());
        assert!(plan(&layout, &with_input("split-right", "4", "1")).is_none());
        assert!(plan(&layout, &with_input("split-right", "5", "1")).is_none());
        assert!(plan(&layout, &with_input("split-right", "6", "1")).is_none());
        assert!(plan(&layout, &with_input("split", "2", "3")).is_none());
        let mut other = layout.clone();
        other.focused = Some(2);
        assert!(plan(&other, &with_input("split-right", "1", "1")).is_none());

        let mut marked = layout.clone();
        marked.marks.insert("_oniniri_1_2".into());
        let command = plan(&marked, &with_input("split-right", "2", "1")).unwrap();
        assert!(command.contains("mark --add _oniniri_1_2_2"));
        assert!(command.contains("unmark _oniniri_1_2_2"));
        assert!(!command.contains("unmark _oniniri_1_2;"));
        assert!(marked.marks.contains("user"));
    }

    #[test]
    fn split_neighbors_follow_tree_order_on_screen() {
        let mut layout = layout();
        assert_eq!(
            plan(&layout, &cmd("split-next", "")).as_deref(),
            Some(
                "[con_id=1] splith, mark --add _oniniri_1_2; \
                 [con_id=2] move container to mark _oniniri_1_2; \
                 [con_id=1] unmark _oniniri_1_2"
            )
        );
        assert!(plan(&layout, &cmd("split-previous", "")).is_none());
        layout.focused = Some(2);
        assert_eq!(
            plan(&layout, &cmd("split-previous", "")).as_deref(),
            Some(
                "[con_id=1] splith, mark --add _oniniri_1_2; \
                 [con_id=2] move container to mark _oniniri_1_2; \
                 [con_id=1] unmark _oniniri_1_2"
            )
        );
        assert_eq!(
            plan(&layout, &cmd("split-next", "")).as_deref(),
            Some(
                "[con_id=2] splith, mark --add _oniniri_2_3; \
                 [con_id=3] move container to mark _oniniri_2_3; \
                 [con_id=2] unmark _oniniri_2_3"
            )
        );
        layout.focused = Some(3);
        assert!(plan(&layout, &cmd("split-next", "")).is_none());
        assert_eq!(
            plan(&layout, &cmd("split-previous", "")).as_deref(),
            Some(
                "[con_id=2] splith, mark --add _oniniri_2_3; \
                 [con_id=3] move container to mark _oniniri_2_3; \
                 [con_id=2] unmark _oniniri_2_3"
            )
        );
        for focused in [Some(4), Some(5), Some(6), None] {
            layout.focused = focused;
            assert!(plan(&layout, &cmd("split-next", "")).is_none());
            assert!(plan(&layout, &cmd("split-previous", "")).is_none());
        }
    }

    #[test]
    fn stack_and_moves_validate_pairs_and_use_marks() {
        let layout = layout();
        assert_eq!(
            plan(&layout, &cmd("stack", "3,2")).as_deref(),
            Some(
                "[con_id=2] splitv, mark --add _oniniri_2_3; \
                 [con_id=3] move container to mark _oniniri_2_3; \
                 [con_id=2] unmark _oniniri_2_3"
            )
        );
        assert_eq!(
            plan(&layout, &cmd("move-before", "3,2")).as_deref(),
            Some(
                "[con_id=2] mark --add _oniniri_3_2; \
                 [con_id=3] move container to mark _oniniri_3_2; \
                 [con_id=2] unmark _oniniri_3_2; \
                 [con_id=3] swap container with con_id 2"
            )
        );
        assert_eq!(
            plan(&layout, &cmd("move-after", "3,2")).as_deref(),
            Some(
                "[con_id=2] mark --add _oniniri_3_2; \
                 [con_id=3] move container to mark _oniniri_3_2; \
                 [con_id=2] unmark _oniniri_3_2"
            )
        );
        for bad in [
            "3", "3,", ",2", "3,2,1", "a,2", "3,b", "3,3", "99,2", "3,99", "4,2", "3,5", "1,6",
            "6,7",
        ] {
            for verb in ["stack", "move-before", "move-after"] {
                assert!(plan(&layout, &cmd(verb, bad)).is_none(), "{verb} {bad}");
            }
        }
    }

    #[test]
    fn workspace_focuses_member_or_active_empty_output() {
        let mut layout = layout();
        assert_eq!(
            plan(&layout, &cmd("workspace", "10")).as_deref(),
            Some("[con_id=2] focus")
        );
        layout.workspaces[0].active_window = None;
        assert_eq!(
            plan(&layout, &cmd("workspace", "10")).as_deref(),
            Some("[con_id=1] focus")
        );
        layout.workspaces[0].active_window = Some(999);
        assert_eq!(
            plan(&layout, &cmd("workspace", "10")).as_deref(),
            Some("[con_id=1] focus")
        );
        layout.workspaces[0].active_window = Some(6);
        assert_eq!(
            plan(&layout, &cmd("workspace", "10")).as_deref(),
            Some("[con_id=1] focus")
        );
        assert_eq!(
            plan(&layout, &cmd("workspace", "20")).as_deref(),
            Some("[con_id=7] focus")
        );
        assert_eq!(
            plan(&layout, &cmd("workspace", "30")).as_deref(),
            Some("focus output HDMI-A-1")
        );
        assert!(plan(&layout, &cmd("workspace", "40")).is_none());
        assert!(plan(&layout, &cmd("workspace", "99")).is_none());
        assert!(plan(&layout, &cmd("workspace", "abc")).is_none());
        layout.outputs[1].name = "HDMI-A-1; kill".into();
        layout.workspaces[2].output = "HDMI-A-1; kill".into();
        assert!(plan(&layout, &cmd("workspace", "30")).is_none());
    }

    #[test]
    fn set_rate_selects_exact_current_resolution_mode() {
        let layout = layout();
        assert_eq!(
            plan(&layout, &cmd("set-rate", "DP-1,59940")).as_deref(),
            Some("output DP-1 mode 1920x1080@59.940Hz")
        );
        assert_eq!(
            plan(&layout, &cmd("set-rate", "DP-1,60000")).as_deref(),
            Some("output DP-1 mode 1920x1080@60.000Hz")
        );
        assert_eq!(
            plan(&layout, &cmd("set-rate", "DP-1,119880")).as_deref(),
            Some("output DP-1 mode 1920x1080@119.880Hz")
        );
        assert!(plan(&layout, &cmd("set-rate", "DP-1,90000")).is_none());
        assert!(plan(&layout, &cmd("set-rate", "DP-1,12345")).is_none());
        for bad in [
            "DP-1",
            "DP-1,",
            ",60000",
            "DP-1,abc",
            "DP-1,60000; kill",
            "DP-1; kill,60000",
            "HDMI-A-1,60000",
            "DP-1,60000,1",
            "DP-1,-60000",
            "DP-1,0",
        ] {
            assert!(plan(&layout, &cmd("set-rate", bad)).is_none(), "{bad}");
        }
        let mut no_mode = layout.clone();
        no_mode.outputs[0].current_mode = None;
        assert!(plan(&no_mode, &cmd("set-rate", "DP-1,60000")).is_none());
        let mut unsafe_name = layout.clone();
        unsafe_name.outputs[0].name = "DP 1".into();
        assert!(plan(&unsafe_name, &cmd("set-rate", "DP 1,60000")).is_none());
    }
}
