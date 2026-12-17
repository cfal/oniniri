//! Serialized Desktop command execution against Niri's request socket.
//!
//! Niri IPC has no transaction or conditional-action primitive. Actions with an
//! explicit window ID (width, maximize-to-edges, close, floating, etc.) are
//! preferred. For focus-relative actions (column moves, consume, tabbed display)
//! we focus the intended window, immediately re-read windows to confirm focus,
//! workspace and column membership, and then issue the action. A small race
//! remains between the confirmation read and the action; on any mismatch,
//! timeout or failure we abort the sequence and do not steal focus back from a
//! conflicting user action.

use super::ipc::Client;
use super::plan::{self, LayoutSnap, Outputs, Windows, Workspaces};
use super::state::{ClientResize, NiriState, ResizeSteps, SplitPair, UndoKind, UndoRecord};
use crate::model::{Command, Service};
use niri_ipc::{Action, ConfiguredMode, SizeChange, WorkspaceReferenceArg};

const WIDTH_SETTLE_TIMEOUT: Duration = Duration::from_millis(500);
const WIDTH_SETTLE_POLL: Duration = Duration::from_millis(15);
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn parse_id(text: &str) -> Option<u64> {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse().ok()
}

fn parse_pair(text: &str) -> Option<(u64, u64)> {
    let (left, right) = text.split_once(',')?;
    Some((parse_id(left)?, parse_id(right)?))
}

async fn act(client: &Client, action: Action) -> bool {
    client.action(action).await.is_ok()
}

async fn fresh_windows(client: &Client) -> Result<Windows, String> {
    Ok(plan::windows_map(client.windows().await?))
}

async fn fresh_workspaces(client: &Client) -> Result<Workspaces, String> {
    Ok(plan::workspaces_map(client.workspaces().await?))
}

/// Reads fresh windows and, when the command carries a captured focus ID,
/// waits briefly (bounded) for Niri to restore focus after a transient null and
/// rejects any different non-null focus. Untagged commands use current focus.
async fn windows_with_expected_focus(
    client: &Client,
    expected_focus: &str,
) -> Option<(Windows, Option<u64>)> {
    let expected = if expected_focus.is_empty() {
        None
    } else {
        Some(parse_id(expected_focus)?)
    };
    let mut windows = fresh_windows(client).await.ok()?;
    let Some(expected) = expected else {
        let focus = plan::focused_window_id(&windows);
        return Some((windows, focus));
    };
    let mut attempts = 0u8;
    loop {
        match plan::focused_window_id(&windows) {
            Some(id) if id == expected => return Some((windows, Some(id))),
            Some(_) => return None,
            None => {
                if attempts >= 5 {
                    return None;
                }
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
                windows = fresh_windows(client).await.ok()?;
            }
        }
    }
}

fn column_size(windows: &Windows, workspace_id: u64, column: usize) -> usize {
    windows
        .values()
        .filter(|window| window.workspace_id == Some(workspace_id))
        .filter_map(plan::tiled_pos)
        .filter(|(col, _)| *col == column)
        .count()
}

fn column_ids_at(windows: &Windows, workspace_id: u64, column: usize) -> Option<Vec<u64>> {
    let mut members: Vec<(usize, u64)> = windows
        .values()
        .filter(|window| window.workspace_id == Some(workspace_id))
        .filter_map(|window| {
            let (col, tile) = plan::tiled_pos(window)?;
            (col == column).then_some((tile, window.id))
        })
        .collect();
    if members.is_empty() {
        return None;
    }
    members.sort_by_key(|(tile, id)| (*tile, *id));
    Some(members.into_iter().map(|(_, id)| id).collect())
}

fn column_signature(windows: &Windows, workspace_id: u64) -> Vec<(usize, Vec<u64>)> {
    plan::tiled_columns(windows, workspace_id)
        .into_iter()
        .map(|column| (column.index, column.ids()))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn split_layout_valid(
    windows: &Windows,
    workspace_id: u64,
    expected_columns: &[(usize, Vec<u64>)],
    expected_focus: Option<u64>,
    focused_id: u64,
    focused_col: usize,
    focused_members: &[u64],
    chosen_id: u64,
    chosen_col: usize,
    chosen_members: &[u64],
) -> bool {
    if column_signature(windows, workspace_id) != expected_columns {
        return false;
    }
    if plan::focused_window_id(windows) != expected_focus {
        return false;
    }
    let Some(focused) = windows.get(&focused_id) else {
        return false;
    };
    let Some(chosen) = windows.get(&chosen_id) else {
        return false;
    };
    if focused.is_floating
        || chosen.is_floating
        || focused.workspace_id != Some(workspace_id)
        || chosen.workspace_id != Some(workspace_id)
    {
        return false;
    }
    if plan::tiled_pos(focused).map(|(column, _)| column) != Some(focused_col)
        || plan::tiled_pos(chosen).map(|(column, _)| column) != Some(chosen_col)
    {
        return false;
    }
    if column_ids_at(windows, workspace_id, focused_col).as_deref() != Some(focused_members) {
        return false;
    }
    if column_ids_at(windows, workspace_id, chosen_col).as_deref() != Some(chosen_members) {
        return false;
    }
    true
}

fn window_width_share(windows: &Windows, state: &NiriState, window_id: u64) -> Option<f64> {
    let window = windows.get(&window_id)?;
    let output_width = plan::output_width_for_window(window, &state.workspaces, &state.outputs)?;
    plan::width_share(window, output_width)
}

fn share_matches(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() <= plan::WIDTH_TOLERANCE
}

// Proportions are rounded by the compositor. A fixed request is already
// an integer in client pixels, so even a nearby old width is not an ACK.
#[derive(Clone, Copy)]
enum Width {
    Client(i32),
    Share(f64),
}

impl Width {
    fn matches(self, windows: &Windows, state: &NiriState, id: u64) -> bool {
        match self {
            Self::Client(px) => windows
                .get(&id)
                .is_some_and(|w| w.layout.window_size.0 == px),
            Self::Share(share) => window_width_share(windows, state, id)
                .is_some_and(|actual| share_matches(actual, share)),
        }
    }

    fn change(self) -> SizeChange {
        match self {
            Self::Client(px) => SizeChange::SetFixed(px),
            Self::Share(share) => SizeChange::SetProportion((share * 100.0).clamp(1.0, 100.0)),
        }
    }
}

enum SettleOutcome {
    Verified(Windows),
    Timeout(Windows),
    Conflict,
}

#[allow(clippy::too_many_arguments)]
async fn wait_split_widths_settled(
    client: &Client,
    state: &NiriState,
    expected_epoch: u64,
    targets: [Width; 2],
    workspace_id: u64,
    expected_columns: &[(usize, Vec<u64>)],
    expected_focus: Option<u64>,
    focused_id: u64,
    focused_col: usize,
    focused_members: &[u64],
    chosen_id: u64,
    chosen_col: usize,
    chosen_members: &[u64],
) -> SettleOutcome {
    let started = Instant::now();
    loop {
        let Ok(windows) = fresh_windows(client).await else {
            return SettleOutcome::Conflict;
        };
        if state.epoch != expected_epoch {
            return SettleOutcome::Conflict;
        }
        if !split_layout_valid(
            &windows,
            workspace_id,
            expected_columns,
            expected_focus,
            focused_id,
            focused_col,
            focused_members,
            chosen_id,
            chosen_col,
            chosen_members,
        ) {
            return SettleOutcome::Conflict;
        }
        if targets[0].matches(&windows, state, focused_id)
            && targets[1].matches(&windows, state, chosen_id)
        {
            return SettleOutcome::Verified(windows);
        }
        if started.elapsed() >= WIDTH_SETTLE_TIMEOUT {
            return SettleOutcome::Timeout(windows);
        }
        tokio::time::sleep(WIDTH_SETTLE_POLL).await;
    }
}

async fn wait_undo_widths_settled(
    client: &Client,
    state: &NiriState,
    expected_epoch: u64,
    before: &LayoutSnap,
    expected_focus: Option<u64>,
    width_restores: &[(u64, Width)],
) -> SettleOutcome {
    let started = Instant::now();
    loop {
        let Ok(windows) = fresh_windows(client).await else {
            return SettleOutcome::Conflict;
        };
        if state.epoch != expected_epoch {
            return SettleOutcome::Conflict;
        }
        if !order_matches_before(&windows, before) {
            return SettleOutcome::Conflict;
        }
        if plan::focused_window_id(&windows) != expected_focus {
            return SettleOutcome::Conflict;
        }
        let mut all_matched = true;
        for (window_id, target) in width_restores {
            let Some(window) = windows.get(window_id) else {
                return SettleOutcome::Conflict;
            };
            if plan::tiled_pos(window).is_none() {
                return SettleOutcome::Conflict;
            }
            if !target.matches(&windows, state, *window_id) {
                all_matched = false;
                break;
            }
        }
        if all_matched {
            return SettleOutcome::Verified(windows);
        }
        if started.elapsed() >= WIDTH_SETTLE_TIMEOUT {
            return SettleOutcome::Timeout(windows);
        }
        tokio::time::sleep(WIDTH_SETTLE_POLL).await;
    }
}

/// Re-check layout order/membership and focus ownership before restoring
/// focus after a split (verified or timed out).
#[allow(clippy::too_many_arguments)]
async fn restore_split_owned_focus(
    client: &Client,
    owned: u64,
    original: u64,
    workspace_id: u64,
    expected_columns: &[(usize, Vec<u64>)],
    focused_id: u64,
    focused_col: usize,
    focused_members: &[u64],
    chosen_id: u64,
    chosen_col: usize,
    chosen_members: &[u64],
) -> Option<Windows> {
    let windows = fresh_windows(client).await.ok()?;
    if !split_layout_valid(
        &windows,
        workspace_id,
        expected_columns,
        Some(owned),
        focused_id,
        focused_col,
        focused_members,
        chosen_id,
        chosen_col,
        chosen_members,
    ) {
        return None;
    }
    if !windows.contains_key(&original)
        || windows
            .get(&original)
            .is_some_and(|window| window.is_focused)
    {
        return Some(windows);
    }
    if client
        .action(Action::FocusWindow { id: original })
        .await
        .is_err()
    {
        return None;
    }
    fresh_windows(client).await.ok()
}

/// Re-check order/membership and focus ownership before restoring focus after
/// an undo (verified or timed out).
async fn restore_undo_owned_focus(
    client: &Client,
    owned: u64,
    original: Option<u64>,
    before: &LayoutSnap,
) -> Option<Windows> {
    let windows = fresh_windows(client).await.ok()?;
    if !order_matches_before(&windows, before) || plan::focused_window_id(&windows) != Some(owned) {
        return None;
    }
    let Some(original) = original else {
        return Some(windows);
    };
    if original == owned
        || !windows.contains_key(&original)
        || windows
            .get(&original)
            .is_some_and(|window| window.is_focused)
    {
        return Some(windows);
    }
    if client
        .action(Action::FocusWindow { id: original })
        .await
        .is_err()
    {
        return None;
    }
    fresh_windows(client).await.ok()
}

enum FocusCheck {
    Confirmed(Windows),
    Conflict,
    Unavailable,
}

/// Focus `target_id` and confirm both focus and the workspace's column layout
/// are unchanged from the plan before issuing a focus-relative action.
async fn focus_and_confirm(
    client: &Client,
    target_id: u64,
    workspace_id: u64,
    expected_columns: &[(usize, Vec<u64>)],
) -> FocusCheck {
    if client
        .action(Action::FocusWindow { id: target_id })
        .await
        .is_err()
    {
        return FocusCheck::Unavailable;
    }
    let Ok(windows) = fresh_windows(client).await else {
        return FocusCheck::Unavailable;
    };
    let Some(window) = windows.get(&target_id) else {
        return FocusCheck::Conflict;
    };
    if window.workspace_id != Some(workspace_id)
        || plan::tiled_pos(window).is_none()
        || !window.is_focused
        || plan::focused_window_id(&windows) != Some(target_id)
    {
        return FocusCheck::Conflict;
    }
    if column_signature(&windows, workspace_id) != expected_columns {
        return FocusCheck::Conflict;
    }
    FocusCheck::Confirmed(windows)
}

/// Restore the original focus only while the focus we deliberately set is
/// still owned. A conflicting concurrent focus change is left untouched.
async fn restore_owned_focus(
    client: &Client,
    owned: u64,
    original: Option<u64>,
) -> Option<Windows> {
    let windows = fresh_windows(client).await.ok()?;
    let Some(original) = original else {
        return Some(windows);
    };
    if original == owned {
        return Some(windows);
    }
    if plan::focused_window_id(&windows) != Some(owned) {
        return Some(windows);
    }
    if !windows.contains_key(&original)
        || windows
            .get(&original)
            .is_some_and(|window| window.is_focused)
    {
        return Some(windows);
    }
    if client
        .action(Action::FocusWindow { id: original })
        .await
        .is_err()
    {
        return None;
    }
    fresh_windows(client).await.ok()
}

fn order_matches_before(windows: &Windows, before: &LayoutSnap) -> bool {
    before.workspaces.iter().all(|(workspace_id, before_ws)| {
        let current = plan::tiled_columns(windows, *workspace_id);
        current.len() == before_ws.columns.len()
            && before_ws
                .columns
                .iter()
                .zip(&current)
                .all(|(before_col, current_col)| before_col.members == current_col.ids())
    })
}

async fn window_available(client: &Client, id: u64) -> bool {
    fresh_windows(client)
        .await
        .is_ok_and(|windows| windows.contains_key(&id))
}

async fn focused_window_available(client: &Client) -> bool {
    fresh_windows(client)
        .await
        .is_ok_and(|windows| plan::focused_window_id(&windows).is_some())
}

async fn workspace_available(client: &Client, id: u64) -> bool {
    fresh_workspaces(client)
        .await
        .is_ok_and(|workspaces| workspaces.contains_key(&id))
}

pub async fn refresh_outputs(client: &Client, state: &mut NiriState) -> bool {
    match client.outputs().await {
        Ok(outputs) => {
            state.apply_outputs(plan::outputs_map(outputs));
            true
        }
        Err(_) => false,
    }
}

pub async fn handle_command(path: &Path, state: &mut NiriState, command: Command) {
    if command.service != Service::Desktop {
        return;
    }
    if command.epoch != 0 && command.epoch != state.epoch {
        return;
    }
    let client = Client::new(path, state.socket_identity);
    handle_command_with_client(&client, state, command).await;
}

async fn handle_command_with_client(client: &Client, state: &mut NiriState, command: Command) {
    let target = command.target.trim().to_string();
    let input = command.input.trim().to_string();
    match command.verb.as_str() {
        "focus" => {
            if let Some(id) = parse_id(&target)
                && window_available(client, id).await
            {
                let _ = client.action(Action::FocusWindow { id }).await;
            }
        }
        "close" => {
            if let Some(id) = parse_id(&target)
                && window_available(client, id).await
            {
                let _ = client.action(Action::CloseWindow { id: Some(id) }).await;
            }
        }
        "maximize" => {
            if let Some(id) = parse_id(&target)
                && window_available(client, id).await
            {
                let _ = client
                    .action(Action::MaximizeWindowToEdges { id: Some(id) })
                    .await;
            }
        }
        "cycle" => cycle_width(client, state, &target).await,
        "width-step" | "height-step" => {
            if let Some(id) = parse_id(&target) {
                step_size(
                    client,
                    state,
                    id,
                    command.verb == "height-step",
                    command.value,
                )
                .await;
            }
        }
        "float" => {
            if let Some(id) = parse_id(&target)
                && window_available(client, id).await
            {
                let _ = client
                    .action(Action::ToggleWindowFloating { id: Some(id) })
                    .await;
            }
        }
        "center" => {
            if let Some(id) = parse_id(&target)
                && window_available(client, id).await
            {
                let _ = client.action(Action::CenterWindow { id: Some(id) }).await;
            }
        }
        "tab" => toggle_tabbed(client, &target, &input).await,
        "detach" => detach_window(client, &target, &input).await,
        "split" | "split-right" | "split-below" => {
            let kind = match command.verb.as_str() {
                "split-right" => SplitKind::Right,
                "split-below" => SplitKind::Below,
                _ => SplitKind::Screen,
            };
            if let Some(partner) = parse_id(&target)
                && (kind == SplitKind::Screen || !input.is_empty())
            {
                split_with_partner(client, state, partner, &input, kind).await;
            }
        }
        "split-next" => split_neighbor(client, state, plan::SplitDirection::Next).await,
        "split-previous" => split_neighbor(client, state, plan::SplitDirection::Previous).await,
        "undo" => {
            // Window menu requests are scoped to the window that offered
            // Undo. Workspace and ctl requests have no such target.
            if target.is_empty()
                || parse_id(&target).is_some_and(|id| {
                    state
                        .undo
                        .as_ref()
                        .is_some_and(|undo| undo.affected_ids.contains(&id))
                })
            {
                perform_undo(client, state).await;
            }
        }
        "scratchpad" => toggle_scratchpad(client).await,
        "overview" => {
            let _ = client.action(Action::ToggleOverview {}).await;
        }
        "outputs" | "resume" => {
            let _ = refresh_outputs(client, state).await;
        }
        "move-before" => {
            if let Some((source, dest)) = parse_pair(&target) {
                move_relative(client, state, source, dest, false, &input).await;
            }
        }
        "move-after" => {
            if let Some((source, dest)) = parse_pair(&target) {
                move_relative(client, state, source, dest, true, &input).await;
            }
        }
        "stack" => {
            if let Some((source, dest)) = parse_pair(&target) {
                stack_columns(client, state, source, dest, &input).await;
            }
        }
        "rate" => cycle_rate(client, state, &target).await,
        "set-rate" => set_rate(client, state, &target).await,
        "move-left" => move_edge(client, &target, MoveEdge::Left, &input).await,
        "move-right" => move_edge(client, &target, MoveEdge::Right, &input).await,
        "move-first" => move_edge(client, &target, MoveEdge::First, &input).await,
        "move-last" => move_edge(client, &target, MoveEdge::Last, &input).await,
        "screenshot-ui" => {
            let _ = client
                .action(Action::Screenshot {
                    show_pointer: true,
                    path: None,
                })
                .await;
        }
        "screenshot-screen" => {
            let _ = client
                .action(Action::ScreenshotScreen {
                    write_to_disk: true,
                    show_pointer: true,
                    path: None,
                })
                .await;
        }
        "screenshot-window" => {
            let id = if target.is_empty() {
                if !focused_window_available(client).await {
                    return;
                }
                None
            } else if let Some(id) = parse_id(&target) {
                if !window_available(client, id).await {
                    return;
                }
                Some(id)
            } else {
                return;
            };
            let _ = client
                .action(Action::ScreenshotWindow {
                    id,
                    write_to_disk: true,
                    show_pointer: false,
                    path: None,
                })
                .await;
        }
        "reload-config" => {
            let _ = client.action(Action::LoadConfigFile { path: None }).await;
        }
        "workspace" => {
            if let Some(id) = parse_id(&target)
                && workspace_available(client, id).await
            {
                let _ = client
                    .action(Action::FocusWorkspace {
                        reference: WorkspaceReferenceArg::Id(id),
                    })
                    .await;
            }
        }
        "stop-cast" => {
            if let Some(session_id) = parse_id(&target) {
                let _ = client.action(Action::StopCast { session_id }).await;
            }
        }
        "cast-window" => {
            let id = if target.is_empty() {
                if !focused_window_available(client).await {
                    return;
                }
                None
            } else if let Some(id) = parse_id(&target) {
                if !window_available(client, id).await {
                    return;
                }
                Some(id)
            } else {
                return;
            };
            let _ = client.action(Action::SetDynamicCastWindow { id }).await;
        }
        "cast-output" => {
            let output = if target.is_empty() {
                None
            } else {
                Some(target.clone())
            };
            let _ = client
                .action(Action::SetDynamicCastMonitor { output })
                .await;
        }
        "clear-cast" => {
            let _ = client.action(Action::ClearDynamicCastTarget {}).await;
        }
        "set-urgent" => {
            if let Some(id) = parse_id(&target)
                && window_available(client, id).await
            {
                let _ = client.action(Action::SetWindowUrgent { id }).await;
            }
        }
        "unset-urgent" => {
            if let Some(id) = parse_id(&target)
                && window_available(client, id).await
            {
                let _ = client.action(Action::UnsetWindowUrgent { id }).await;
            }
        }
        _ => {}
    }
}

async fn step_size(client: &Client, state: &mut NiriState, id: u64, height: bool, delta: i32) {
    if !matches!(delta, -5 | 5) {
        return;
    }
    let index = usize::from(height);
    let previous = state.resize_steps[index].take();
    let Ok(windows) = fresh_windows(client).await else {
        return;
    };
    let Some(size) = windows.get(&id).and_then(|w| state.tile_dimensions(w)) else {
        return;
    };
    let axis = size[index];
    let mut steps = previous
        .and_then(|mut s| s.reconcile(id, state.epoch, axis).then_some(s))
        .unwrap_or_else(|| ResizeSteps {
            id,
            epoch: state.epoch,
            observed: axis,
            targets: Default::default(),
            last_step: Instant::now(),
        });
    let current = steps
        .targets
        .back()
        .copied()
        .unwrap_or_else(|| axis.percent());
    if (delta < 0 && current <= 5) || (delta > 0 && current >= 100) {
        state.resize_steps[index] = Some(steps);
        return;
    }
    // Niri proportions deduct gaps, but our labels measure the actual tile.
    // Bound each request even if several steps arrive before a client commits.
    let next = current.saturating_add(delta).clamp(5, 100);
    let tile = axis.available * f64::from(next) / 100.0;
    let decoration = (axis.tile - f64::from(axis.client)).max(0.0);
    let change = SizeChange::SetFixed((tile - decoration).round().max(1.0) as i32);
    let action = if height {
        Action::SetWindowHeight {
            id: Some(id),
            change,
        }
    } else {
        Action::SetWindowWidth {
            id: Some(id),
            change,
        }
    };
    if act(client, action).await {
        // Keep at most one full sweep of the range. Never poll or block the
        // Desktop queue waiting for a client to accept a requested size.
        if steps.targets.len() == 20 {
            steps.targets.pop_front();
        }
        steps.targets.push_back(next);
        steps.last_step = Instant::now();
        state.resize_steps[index] = Some(steps);
    }
}

async fn cycle_width(client: &Client, state: &mut NiriState, target: &str) {
    let windows = match fresh_windows(client).await {
        Ok(windows) => windows,
        Err(_) => return,
    };
    let target_id = if target.is_empty() {
        match plan::focused_window_id(&windows) {
            Some(id) => id,
            None => return,
        }
    } else {
        match parse_id(target) {
            Some(id) => id,
            None => return,
        }
    };
    let Some(window) = windows.get(&target_id).cloned() else {
        return;
    };
    let workspaces = match fresh_workspaces(client).await {
        Ok(workspaces) => workspaces,
        Err(_) => return,
    };
    let outputs = match client.outputs().await {
        Ok(outputs) => plan::outputs_map(outputs),
        Err(_) => return,
    };
    state.apply_outputs(outputs.clone());
    let Some(output_width) = plan::output_width_for_window(&window, &workspaces, &outputs) else {
        return;
    };
    let step = match plan::width_cycle_step(&window, output_width) {
        Ok(step) => step,
        Err(_) => return,
    };
    match step {
        plan::WidthStep::SetProportion(percent) => {
            let _ = act(
                client,
                Action::SetWindowWidth {
                    id: Some(target_id),
                    change: SizeChange::SetProportion(percent),
                },
            )
            .await;
        }
        plan::WidthStep::MaximizeToEdges => {
            let _ = act(
                client,
                Action::MaximizeWindowToEdges {
                    id: Some(target_id),
                },
            )
            .await;
        }
    }
}

async fn toggle_tabbed(client: &Client, target: &str, expected_focus: &str) {
    let Some(id) = parse_id(target) else {
        return;
    };
    let Some((windows, original_focus)) = windows_with_expected_focus(client, expected_focus).await
    else {
        return;
    };
    let Some(window) = windows.get(&id) else {
        return;
    };
    if window.is_floating || plan::tiled_pos(window).is_none() {
        return;
    }
    let Some(workspace_id) = window.workspace_id else {
        return;
    };
    let expected = column_signature(&windows, workspace_id);
    if !matches!(
        focus_and_confirm(client, id, workspace_id, &expected).await,
        FocusCheck::Confirmed(_)
    ) {
        return;
    }
    if !act(client, Action::ToggleColumnTabbedDisplay {}).await {
        return;
    }
    if original_focus != Some(id) {
        let _ = restore_owned_focus(client, id, original_focus).await;
    }
}

async fn detach_window(client: &Client, target: &str, expected_focus: &str) {
    let Some(id) = parse_id(target) else {
        return;
    };
    let Some((windows, original_focus)) = windows_with_expected_focus(client, expected_focus).await
    else {
        return;
    };
    let Some(window) = windows.get(&id) else {
        return;
    };
    let Some((column, _)) = plan::tiled_pos(window) else {
        return;
    };
    let Some(workspace_id) = window.workspace_id else {
        return;
    };
    if column_size(&windows, workspace_id, column) <= 1 {
        return;
    }
    if !act(client, Action::ConsumeOrExpelWindowRight { id: Some(id) }).await {
        return;
    }
    let Ok(after) = fresh_windows(client).await else {
        return;
    };
    // Only restore focus if the action itself moved focus to the expelled
    // window. If the user focused something else meanwhile, leave it alone.
    if let Some(original) = original_focus
        && original != id
        && plan::focused_window_id(&after) == Some(id)
        && after.contains_key(&original)
        && !after[&original].is_focused
    {
        let _ = client.action(Action::FocusWindow { id: original }).await;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SplitKind {
    /// The existing Shift, menu and ctl actions preserve left-to-right order.
    Screen,
    /// The strip control always places the partner after the focused tile.
    Right,
    Below,
}

async fn split_with_partner(
    client: &Client,
    state: &mut NiriState,
    partner_id: u64,
    expected_focus: &str,
    kind: SplitKind,
) {
    let expected_focus_id = if expected_focus.is_empty() {
        None
    } else {
        match parse_id(expected_focus) {
            Some(id) => Some(id),
            None => return,
        }
    };
    let Some((windows, focused_id)) = windows_with_expected_focus(client, expected_focus).await
    else {
        return;
    };
    let Some(focused_id) = focused_id else {
        return;
    };
    if plan::split_pair_for_partner(&windows, focused_id, partner_id).is_err() {
        return;
    }
    if expected_focus_id.is_some() {
        // UI split gestures accept only single-window columns. Stacked targets,
        // including hidden siblings, must be rejected before any action.
        let Some(focused) = windows.get(&focused_id) else {
            return;
        };
        let Some(partner) = windows.get(&partner_id) else {
            return;
        };
        let Some((focused_col, _)) = plan::tiled_pos(focused) else {
            return;
        };
        let Some((partner_col, _)) = plan::tiled_pos(partner) else {
            return;
        };
        let Some(workspace_id) = focused.workspace_id else {
            return;
        };
        if column_size(&windows, workspace_id, focused_col) > 1
            || column_size(&windows, workspace_id, partner_col) > 1
        {
            return;
        }
    }
    let Some(workspace_id) = windows
        .get(&focused_id)
        .and_then(|window| window.workspace_id)
    else {
        return;
    };
    execute_split(
        client,
        state,
        windows,
        focused_id,
        partner_id,
        workspace_id,
        kind,
    )
    .await;
}
async fn split_neighbor(client: &Client, state: &mut NiriState, direction: plan::SplitDirection) {
    let windows = match fresh_windows(client).await {
        Ok(windows) => windows,
        Err(_) => return,
    };
    let Some(focused_id) = plan::focused_window_id(&windows) else {
        return;
    };
    let Some((left, right)) = plan::split_neighbor_pair(&windows, focused_id, direction) else {
        return;
    };
    let chosen_id = if focused_id == left { right } else { left };
    let Some(workspace_id) = windows
        .get(&focused_id)
        .and_then(|window| window.workspace_id)
    else {
        return;
    };
    execute_split(
        client,
        state,
        windows,
        focused_id,
        chosen_id,
        workspace_id,
        SplitKind::Screen,
    )
    .await;
}

/// Join exactly two single-window columns. A pre-existing tabbed display
/// or manual height must not turn this into tabs or an uneven stack.
async fn split_below(
    client: &Client,
    state: &mut NiriState,
    mut windows: Windows,
    workspace_id: u64,
    focused_id: u64,
    chosen_id: u64,
    mut columns: Vec<(usize, Vec<u64>)>,
) {
    let Some(anchor) = columns
        .windows(2)
        .position(|pair| pair[0].1 == [focused_id] && pair[1].1 == [chosen_id])
    else {
        return;
    };
    for action in [
        Action::SetColumnDisplay {
            display: niri_ipc::ColumnDisplay::Normal,
        },
        Action::ConsumeWindowIntoColumn {},
    ] {
        if plan::focused_window_id(&windows) != Some(focused_id)
            || column_signature(&windows, workspace_id) != columns
            || !act(client, action).await
        {
            return;
        }
        let Ok(updated) = fresh_windows(client).await else {
            return;
        };
        windows = updated;
    }
    columns[anchor].1.push(chosen_id);
    columns.remove(anchor + 1);
    for (index, _) in &mut columns[anchor + 1..] {
        *index -= 1;
    }
    if plan::focused_window_id(&windows) != Some(focused_id)
        || column_signature(&windows, workspace_id) != columns
    {
        return;
    }
    state.windows = windows;
    let _ = act(
        client,
        Action::SetWindowHeight {
            id: Some(focused_id),
            change: SizeChange::SetProportion(50.0),
        },
    )
    .await;
}

impl SplitPair {
    /// The two windows must still be adjacent singletons in the saved order.
    /// Let unrelated windows open or close without losing the pair.
    fn left_peer(
        self,
        windows: &Windows,
        columns: &[(usize, Vec<u64>)],
        workspace: u64,
        focused: u64,
        chosen: u64,
    ) -> Option<u64> {
        let [left, right] = self.ids;
        (self.workspace == workspace
            && right == focused
            && left != chosen
            && columns
                .windows(2)
                .any(|p| p[0].1 == [left] && p[1].1 == [right])
            && self
                .ids
                .map(|id| windows.get(&id).map(|w| w.layout.tile_size.0))
                == self.widths.map(Some))
        .then_some(left)
    }
}

async fn execute_split(
    client: &Client,
    state: &mut NiriState,
    initial: Windows,
    focused_id: u64,
    chosen_id: u64,
    workspace_id: u64,
    kind: SplitKind,
) {
    if focused_id == chosen_id {
        return;
    }
    let before = plan::layout_snap(&initial, &state.workspaces, &state.outputs, &[workspace_id]);
    let ids = [focused_id, chosen_id];
    let (undo_kind, baselines, targets) = if kind == SplitKind::Right {
        // Niri sets client width. Divide the focused tile, then subtract
        // each client's own decoration width from its half.
        let half = initial[&focused_id].layout.tile_size.0 / 2.0;
        let client_widths = ids.map(|id| {
            let layout = &initial[&id].layout;
            let before = layout.window_size.0;
            let decoration = (layout.tile_size.0 - f64::from(before)).max(0.0);
            let after = (half - decoration).round().max(1.0) as i32;
            ClientResize { id, before, after }
        });
        (
            UndoKind::SplitRight { client_widths },
            client_widths.map(|r| Width::Client(r.before)),
            client_widths.map(|r| Width::Client(r.after)),
        )
    } else {
        let [Some(a), Some(b)] = ids.map(|id| window_width_share(&initial, state, id)) else {
            return;
        };
        (
            UndoKind::Split,
            [Width::Share(a), Width::Share(b)],
            [Width::Share(0.5); 2],
        )
    };
    let mut current = initial;
    if current
        .get(&focused_id)
        .is_none_or(|window| window.workspace_id != Some(workspace_id))
        || current
            .get(&chosen_id)
            .is_none_or(|window| window.workspace_id != Some(workspace_id))
    {
        return;
    }
    // Expel selected windows from stacked columns using explicit IDs.
    for selected in [focused_id, chosen_id] {
        let Some(window) = current.get(&selected).cloned() else {
            return;
        };
        let Some((column, _)) = plan::tiled_pos(&window) else {
            return;
        };
        if column_size(&current, workspace_id, column) > 1 {
            state.forget_layout();
            if client
                .action(Action::ConsumeOrExpelWindowRight { id: Some(selected) })
                .await
                .is_err()
            {
                return;
            }
            current = match fresh_windows(client).await {
                Ok(windows) => windows,
                Err(_) => return,
            };
            let Some(after) = current.get(&selected) else {
                return;
            };
            if after.workspace_id != Some(workspace_id) {
                return;
            }
            let Some((after_col, _)) = plan::tiled_pos(after) else {
                return;
            };
            if column_size(&current, workspace_id, after_col) > 1 {
                return;
            }
        }
    }

    let Some(focused) = current.get(&focused_id).cloned() else {
        return;
    };
    let Some(chosen) = current.get(&chosen_id).cloned() else {
        return;
    };
    if focused.is_floating
        || chosen.is_floating
        || focused.workspace_id != Some(workspace_id)
        || chosen.workspace_id != Some(workspace_id)
    {
        return;
    }
    let (Some((focused_col, _)), Some((chosen_col, _))) =
        (plan::tiled_pos(&focused), plan::tiled_pos(&chosen))
    else {
        return;
    };
    if focused_col == chosen_col {
        return;
    }
    let target_index = match kind {
        SplitKind::Screen => plan::split_target_index(focused_col, chosen_col),
        SplitKind::Right | SplitKind::Below => {
            plan::move_target_index(chosen_col, focused_col, true)
        }
    };
    let Some(target_index) = target_index else {
        return;
    };
    let Some(focused_members) = column_ids_at(&current, workspace_id, focused_col) else {
        return;
    };
    let Some(chosen_members) = column_ids_at(&current, workspace_id, chosen_col) else {
        return;
    };
    if let Some(current_focus) = plan::focused_window_id(&current)
        && current_focus != focused_id
        && current_focus != chosen_id
    {
        return;
    }
    let pre_move_columns = column_signature(&current, workspace_id);
    let Some(expected_columns) =
        plan::expected_after_column_move(&pre_move_columns, &chosen_members, target_index)
    else {
        return;
    };

    let mut latest = current;
    let mut owned_focus: Option<u64> = None;
    if chosen_col != target_index {
        latest = match focus_and_confirm(client, chosen_id, workspace_id, &pre_move_columns).await {
            FocusCheck::Confirmed(windows) => windows,
            _ => return,
        };
        if column_ids_at(&latest, workspace_id, focused_col).as_deref()
            != Some(focused_members.as_slice())
            || column_ids_at(&latest, workspace_id, chosen_col).as_deref()
                != Some(chosen_members.as_slice())
        {
            return;
        }
        let previous = state.split_pair;
        state.forget_layout();
        let moved = act(
            client,
            Action::MoveColumnToIndex {
                index: target_index,
            },
        )
        .await;
        latest = match fresh_windows(client).await {
            Ok(windows) => windows,
            Err(_) => return,
        };
        // A glyph needs the partner focused only during the move. Give
        // keyboard input back before a client can delay or reject a resize.
        // On failure the compositor may still have applied the move.
        if !moved || kind != SplitKind::Screen {
            let actual = column_signature(&latest, workspace_id);
            if plan::focused_window_id(&latest) != Some(chosen_id)
                || !(actual == expected_columns || (!moved && actual == pre_move_columns))
            {
                return;
            }
            // Moving a distant partner scrolls the viewport to it. For
            // A | B -> A | (B/C), focusing B alone leaves A offscreen.
            // Reveal A first, then return to B before consuming C.
            if moved
                && kind == SplitKind::Below
                && let Some(left) = previous.and_then(|pair| {
                    pair.left_peer(
                        &latest,
                        &pre_move_columns,
                        workspace_id,
                        focused_id,
                        chosen_id,
                    )
                })
            {
                match focus_and_confirm(client, left, workspace_id, &actual).await {
                    FocusCheck::Confirmed(_) => {}
                    FocusCheck::Conflict => return,
                    FocusCheck::Unavailable => {
                        if let Ok(check) = fresh_windows(client).await
                            && matches!(plan::focused_window_id(&check), Some(id) if id == left || id == chosen_id)
                            && column_signature(&check, workspace_id) == actual
                        {
                            let _ = act(client, Action::FocusWindow { id: focused_id }).await;
                        }
                        return;
                    }
                }
            }
            latest = match focus_and_confirm(client, focused_id, workspace_id, &actual).await {
                FocusCheck::Confirmed(windows) => windows,
                _ => return,
            };
            if !moved {
                return;
            }
        } else {
            owned_focus = Some(chosen_id);
        }
    }
    // Removing a partner from the left shifts the anchor one column left
    // when the partner crosses it. Derive its new position from the plan.
    let Some(focused_col) = expected_columns
        .iter()
        .find_map(|(column, ids)| (ids == &focused_members).then_some(*column))
    else {
        return;
    };
    let expected_focus = Some(owned_focus.unwrap_or(focused_id));
    if !split_layout_valid(
        &latest,
        workspace_id,
        &expected_columns,
        expected_focus,
        focused_id,
        focused_col,
        &focused_members,
        chosen_id,
        target_index,
        &chosen_members,
    ) {
        return;
    }

    state.forget_layout();
    if kind == SplitKind::Below {
        split_below(
            client,
            state,
            latest,
            workspace_id,
            focused_id,
            chosen_id,
            expected_columns,
        )
        .await;
        return;
    }
    // Leaving maximize-to-edges (F2) can restore the pre-maximize scroll
    // position. If the anchor used to be on the right, shrinking it directly
    // reveals its left neighbor and leaves the requested partner offscreen.
    // First turn the existing full width into a regular column at that same
    // width. This keeps the viewport on the anchor without focusing its partner.
    let clear_saved_view = kind == SplitKind::Right
        && focused_col > 1
        && plan::output_width_for_window(&focused, &state.workspaces, &state.outputs)
            .is_some_and(|width| (focused.layout.tile_size.0 - width).abs() < 1.0);
    let prepare = clear_saved_view.then_some((0, baselines[0]));
    for (index, target) in prepare.into_iter().chain(targets.into_iter().enumerate()) {
        let id = ids[index];
        latest = match fresh_windows(client).await {
            Ok(windows) => windows,
            Err(_) => return,
        };
        if !split_layout_valid(
            &latest,
            workspace_id,
            &expected_columns,
            expected_focus,
            focused_id,
            focused_col,
            &focused_members,
            chosen_id,
            target_index,
            &chosen_members,
        ) {
            return;
        }
        if !baselines[index].matches(&latest, state, id) {
            if let Some(owned) = owned_focus {
                let _ = restore_split_owned_focus(
                    client,
                    owned,
                    focused_id,
                    workspace_id,
                    &expected_columns,
                    focused_id,
                    focused_col,
                    &focused_members,
                    chosen_id,
                    target_index,
                    &chosen_members,
                )
                .await;
            }
            return;
        }
        let change = target.change();
        if client
            .action(Action::SetWindowWidth {
                id: Some(id),
                change,
            })
            .await
            .is_err()
        {
            if let Some(owned) = owned_focus {
                let _ = restore_split_owned_focus(
                    client,
                    owned,
                    focused_id,
                    workspace_id,
                    &expected_columns,
                    focused_id,
                    focused_col,
                    &focused_members,
                    chosen_id,
                    target_index,
                    &chosen_members,
                )
                .await;
            }
            return;
        }
    }
    let (after_windows, verified) = match wait_split_widths_settled(
        client,
        state,
        state.epoch,
        targets,
        workspace_id,
        &expected_columns,
        expected_focus,
        focused_id,
        focused_col,
        &focused_members,
        chosen_id,
        target_index,
        &chosen_members,
    )
    .await
    {
        SettleOutcome::Verified(windows) => (windows, true),
        SettleOutcome::Timeout(windows) => (windows, false),
        SettleOutcome::Conflict => return,
    };

    let observed = ids.map(|id| after_windows[&id].layout.tile_size.0);
    let final_windows = if let Some(owned) = owned_focus {
        match restore_split_owned_focus(
            client,
            owned,
            focused_id,
            workspace_id,
            &expected_columns,
            focused_id,
            focused_col,
            &focused_members,
            chosen_id,
            target_index,
            &chosen_members,
        )
        .await
        {
            Some(windows) => windows,
            None => return,
        }
    } else if plan::focused_window_id(&after_windows) == Some(chosen_id)
        && after_windows.contains_key(&focused_id)
        && !after_windows[&focused_id].is_focused
    {
        let _ = client.action(Action::FocusWindow { id: focused_id }).await;
        fresh_windows(client).await.unwrap_or(after_windows)
    } else if !verified && kind == SplitKind::Screen {
        let Ok(windows) = fresh_windows(client).await else {
            return;
        };
        windows
    } else {
        after_windows
    };
    // Rounded widths can land just outside the requested share; the bounded
    // settle wait above tolerates rounding, and this final guard rejects any
    // concurrent reorder/focus/width conflict before recording undo.
    if !split_layout_valid(
        &final_windows,
        workspace_id,
        &expected_columns,
        Some(focused_id),
        focused_id,
        focused_col,
        &focused_members,
        chosen_id,
        target_index,
        &chosen_members,
    ) {
        return;
    }
    // Gaps can leave two stable, equal halves outside the tolerance for
    // proportional Undo. Remember their actual widths for viewport placement
    // only. Never infer that a timed-out resize is safe to undo.
    let widths = ids.map(|id| final_windows[&id].layout.tile_size.0);
    let settled = verified
        && targets[0].matches(&final_windows, state, focused_id)
        && targets[1].matches(&final_windows, state, chosen_id);
    let gapped_pair = kind == SplitKind::Screen
        && widths == observed
        && widths[0] > 0.0
        && (widths[0] - widths[1]).abs() <= 1.0
        && plan::output_width_for_window(&focused, &state.workspaces, &state.outputs)
            .is_some_and(|output| widths[0] + widths[1] <= output);
    if settled || gapped_pair {
        let reverse = focused_col > target_index;
        state.split_pair = Some(SplitPair {
            workspace: workspace_id,
            ids: if reverse {
                [chosen_id, focused_id]
            } else {
                ids
            },
            widths: if reverse {
                [widths[1], widths[0]]
            } else {
                widths
            },
        });
    }
    if !settled {
        return;
    }
    state.windows = final_windows.clone();
    let after = plan::layout_snap(
        &final_windows,
        &state.workspaces,
        &state.outputs,
        &[workspace_id],
    );
    let mut affected_ids = focused_members.clone();
    affected_ids.extend(chosen_members.iter().copied());
    affected_ids.sort_unstable();
    affected_ids.dedup();
    let (moved_members, moved_original_index) = if chosen_col != target_index {
        (chosen_members.clone(), Some(chosen_col))
    } else {
        (Vec::new(), None)
    };
    state.undo = Some(UndoRecord {
        kind: undo_kind,
        before,
        after,
        affected_ids,
        moved_members,
        moved_original_index,
    });
}

async fn move_relative(
    client: &Client,
    state: &mut NiriState,
    source_id: u64,
    dest_id: u64,
    after: bool,
    expected_focus: &str,
) {
    if source_id == dest_id {
        return;
    }
    let Some((windows, resolved_focus)) = windows_with_expected_focus(client, expected_focus).await
    else {
        return;
    };
    let Some(source) = windows.get(&source_id) else {
        return;
    };
    let Some(dest) = windows.get(&dest_id) else {
        return;
    };
    if source.is_floating || dest.is_floating {
        return;
    }
    let Some(source_pos) = plan::tiled_pos(source) else {
        return;
    };
    let Some(dest_pos) = plan::tiled_pos(dest) else {
        return;
    };
    let (Some(source_ws), Some(dest_ws)) = (source.workspace_id, dest.workspace_id) else {
        return;
    };
    let original_focus = resolved_focus.or_else(|| plan::focused_window_id(&windows));

    if source_ws == dest_ws {
        if source_pos.0 == dest_pos.0 {
            return;
        }
        let Some(target_index) = plan::move_target_index(source_pos.0, dest_pos.0, after) else {
            return;
        };
        if target_index == source_pos.0 {
            return;
        }
        let before = plan::layout_snap(&windows, &state.workspaces, &state.outputs, &[source_ws]);
        let pre_columns = column_signature(&windows, source_ws);
        let Some(source_members) = column_ids_at(&windows, source_ws, source_pos.0) else {
            return;
        };
        let Some(expected_columns) =
            plan::expected_after_column_move(&pre_columns, &source_members, target_index)
        else {
            return;
        };
        let confirmed = match focus_and_confirm(client, source_id, source_ws, &pre_columns).await {
            FocusCheck::Confirmed(windows) => windows,
            _ => return,
        };
        if column_ids_at(&confirmed, source_ws, source_pos.0).as_deref()
            != Some(source_members.as_slice())
        {
            return;
        }
        state.forget_layout();
        if client
            .action(Action::MoveColumnToIndex {
                index: target_index,
            })
            .await
            .is_err()
        {
            return;
        }
        let after_windows = match fresh_windows(client).await {
            Ok(windows) => windows,
            Err(_) => return,
        };
        if column_signature(&after_windows, source_ws) != expected_columns
            || plan::focused_window_id(&after_windows) != Some(source_id)
        {
            return;
        }
        let final_windows = restore_owned_focus(client, source_id, original_focus)
            .await
            .unwrap_or_else(|| after_windows.clone());
        let expected_final_focus = original_focus.or(Some(source_id));
        if column_signature(&final_windows, source_ws) != expected_columns
            || plan::focused_window_id(&final_windows) != expected_final_focus
        {
            return;
        }
        state.windows = final_windows.clone();
        let after = plan::layout_snap(
            &final_windows,
            &state.workspaces,
            &state.outputs,
            &[source_ws],
        );
        state.undo = Some(UndoRecord {
            kind: UndoKind::Move,
            before,
            after,
            affected_ids: source_members.clone(),
            moved_members: source_members,
            moved_original_index: Some(source_pos.0),
        });
        return;
    }

    // Cross-workspace/output move: move the whole column preserving siblings.
    let Some(source_members) = column_ids_at(&windows, source_ws, source_pos.0) else {
        return;
    };
    let expected_source = column_signature(&windows, source_ws);
    if !matches!(
        focus_and_confirm(client, source_id, source_ws, &expected_source).await,
        FocusCheck::Confirmed(_)
    ) {
        return;
    }
    state.forget_layout();
    if client
        .action(Action::MoveColumnToWorkspace {
            reference: WorkspaceReferenceArg::Id(dest_ws),
            focus: false,
        })
        .await
        .is_err()
    {
        return;
    }
    let mut current = match fresh_windows(client).await {
        Ok(windows) => windows,
        Err(_) => return,
    };
    let Some(source_after) = current.get(&source_id) else {
        return;
    };
    if source_after.workspace_id != Some(dest_ws) {
        return;
    }
    let Some((source_col, _)) = plan::tiled_pos(source_after) else {
        return;
    };
    if column_ids_at(&current, dest_ws, source_col).as_deref() != Some(source_members.as_slice()) {
        return;
    }
    let Some(dest_after) = current.get(&dest_id) else {
        return;
    };
    if dest_after.workspace_id != Some(dest_ws) {
        return;
    }
    let Some((dest_col, _)) = plan::tiled_pos(dest_after) else {
        return;
    };
    let Some(target_index) = plan::move_target_index(source_col, dest_col, after) else {
        return;
    };
    if target_index != source_col {
        let expected_dest = column_signature(&current, dest_ws);
        current = match focus_and_confirm(client, source_id, dest_ws, &expected_dest).await {
            FocusCheck::Confirmed(windows) => windows,
            _ => return,
        };
        if column_ids_at(&current, dest_ws, source_col).as_deref()
            != Some(source_members.as_slice())
        {
            return;
        }
        if client
            .action(Action::MoveColumnToIndex {
                index: target_index,
            })
            .await
            .is_err()
        {
            return;
        }
        current = match fresh_windows(client).await {
            Ok(windows) => windows,
            Err(_) => return,
        };
        if column_ids_at(&current, dest_ws, target_index).as_deref()
            != Some(source_members.as_slice())
            || plan::focused_window_id(&current) != Some(source_id)
        {
            return;
        }
    }
    let final_windows = restore_owned_focus(client, source_id, original_focus)
        .await
        .unwrap_or(current);
    state.windows = final_windows;
}

async fn stack_columns(
    client: &Client,
    state: &mut NiriState,
    source_id: u64,
    dest_id: u64,
    expected_focus: &str,
) {
    if source_id == dest_id {
        return;
    }
    let Some((windows, resolved_focus)) = windows_with_expected_focus(client, expected_focus).await
    else {
        return;
    };
    let Some(source) = windows.get(&source_id) else {
        return;
    };
    let Some(dest) = windows.get(&dest_id) else {
        return;
    };
    if source.is_floating || dest.is_floating {
        return;
    }
    let Some(source_pos) = plan::tiled_pos(source) else {
        return;
    };
    let Some(dest_pos) = plan::tiled_pos(dest) else {
        return;
    };
    let (Some(source_ws), Some(dest_ws)) = (source.workspace_id, dest.workspace_id) else {
        return;
    };
    if source_ws == dest_ws && source_pos.0 == dest_pos.0 {
        return;
    }
    let Some(source_members) = column_ids_at(&windows, source_ws, source_pos.0) else {
        return;
    };
    let original_focus = resolved_focus.or_else(|| plan::focused_window_id(&windows));
    let mut current = windows;
    let mut undo_cleared = false;
    let mut last_owned_focus: Option<u64> = None;

    if source_ws != dest_ws {
        let expected = column_signature(&current, source_ws);
        if !matches!(
            focus_and_confirm(client, source_id, source_ws, &expected).await,
            FocusCheck::Confirmed(_)
        ) {
            return;
        }
        last_owned_focus = Some(source_id);
        state.forget_layout();
        undo_cleared = true;
        if client
            .action(Action::MoveColumnToWorkspace {
                reference: WorkspaceReferenceArg::Id(dest_ws),
                focus: false,
            })
            .await
            .is_err()
        {
            return;
        }
        current = match fresh_windows(client).await {
            Ok(windows) => windows,
            Err(_) => return,
        };
        let Some(source_after) = current.get(&source_id) else {
            return;
        };
        if source_after.workspace_id != Some(dest_ws) {
            return;
        }
        let Some((source_col, _)) = plan::tiled_pos(source_after) else {
            return;
        };
        if column_ids_at(&current, dest_ws, source_col).as_deref()
            != Some(source_members.as_slice())
        {
            return;
        }
        if !source_members.iter().all(|member| {
            current.get(member).is_some_and(|window| {
                window.workspace_id == Some(dest_ws) && plan::tiled_pos(window).is_some()
            })
        }) {
            return;
        }
    }

    let mut positioned = false;
    for _ in 0..4 {
        let Some(source) = current.get(&source_id) else {
            return;
        };
        let Some(dest) = current.get(&dest_id) else {
            return;
        };
        if source.workspace_id != Some(dest_ws) || dest.workspace_id != Some(dest_ws) {
            return;
        }
        let (Some((source_col, _)), Some((dest_col, _))) =
            (plan::tiled_pos(source), plan::tiled_pos(dest))
        else {
            return;
        };
        if source_col == dest_col || source_col == dest_col + 1 {
            positioned = true;
            break;
        }
        let Some(target_index) = plan::move_target_index(source_col, dest_col, true) else {
            return;
        };
        if target_index == source_col {
            return;
        }
        let expected = column_signature(&current, dest_ws);
        if !matches!(
            focus_and_confirm(client, source_id, dest_ws, &expected).await,
            FocusCheck::Confirmed(_)
        ) {
            return;
        }
        last_owned_focus = Some(source_id);
        if !undo_cleared {
            state.forget_layout();
            undo_cleared = true;
        }
        if client
            .action(Action::MoveColumnToIndex {
                index: target_index,
            })
            .await
            .is_err()
        {
            return;
        }
        current = match fresh_windows(client).await {
            Ok(windows) => windows,
            Err(_) => return,
        };
        if column_ids_at(&current, dest_ws, target_index).as_deref()
            != Some(source_members.as_slice())
        {
            return;
        }
    }
    if !positioned {
        return;
    }

    let max_steps = current.len() * 2 + source_members.len() * 2 + 8;
    let mut steps = 0;
    loop {
        if steps >= max_steps {
            return;
        }
        let Some(dest) = current.get(&dest_id) else {
            return;
        };
        if dest.workspace_id != Some(dest_ws) {
            return;
        }
        let Some((dest_col, _)) = plan::tiled_pos(dest) else {
            return;
        };
        let mut unmerged_column: Option<usize> = None;
        let mut all_merged = true;
        for member in &source_members {
            let Some(window) = current.get(member) else {
                return;
            };
            if window.workspace_id != Some(dest_ws) {
                return;
            }
            let Some((column, _)) = plan::tiled_pos(window) else {
                return;
            };
            if column == dest_col {
                continue;
            }
            all_merged = false;
            if unmerged_column.is_some_and(|existing| existing != column) {
                return;
            }
            unmerged_column = Some(column);
        }
        if all_merged {
            break;
        }
        let Some(source_col) = unmerged_column else {
            return;
        };
        if source_col != dest_col + 1 {
            let Some(representative) = source_members.iter().copied().find(|member| {
                current
                    .get(member)
                    .and_then(plan::tiled_pos)
                    .is_some_and(|(column, _)| column == source_col)
            }) else {
                return;
            };
            let Some(target_index) = plan::move_target_index(source_col, dest_col, true) else {
                return;
            };
            if target_index == source_col {
                return;
            }
            let expected = column_signature(&current, dest_ws);
            if !matches!(
                focus_and_confirm(client, representative, dest_ws, &expected).await,
                FocusCheck::Confirmed(_)
            ) {
                return;
            }
            last_owned_focus = Some(representative);
            if !undo_cleared {
                state.forget_layout();
                undo_cleared = true;
            }
            if client
                .action(Action::MoveColumnToIndex {
                    index: target_index,
                })
                .await
                .is_err()
            {
                return;
            }
            current = match fresh_windows(client).await {
                Ok(windows) => windows,
                Err(_) => return,
            };
            if current
                .get(&representative)
                .and_then(plan::tiled_pos)
                .map(|(column, _)| column)
                != Some(target_index)
            {
                return;
            }
            steps += 1;
            continue;
        }
        let before_signature = column_signature(&current, dest_ws);
        if !matches!(
            focus_and_confirm(client, dest_id, dest_ws, &before_signature).await,
            FocusCheck::Confirmed(_)
        ) {
            return;
        }
        last_owned_focus = Some(dest_id);
        if !undo_cleared {
            state.forget_layout();
            undo_cleared = true;
        }
        if client
            .action(Action::ConsumeWindowIntoColumn {})
            .await
            .is_err()
        {
            return;
        }
        current = match fresh_windows(client).await {
            Ok(windows) => windows,
            Err(_) => return,
        };
        steps += 1;
        if column_signature(&current, dest_ws) == before_signature {
            return;
        }
    }

    let final_windows = match last_owned_focus {
        Some(owned) => restore_owned_focus(client, owned, original_focus)
            .await
            .unwrap_or(current),
        None => current,
    };
    state.windows = final_windows;
}

async fn perform_undo(client: &Client, state: &mut NiriState) {
    let Some(record) = state.undo.clone() else {
        return;
    };
    let windows = match fresh_windows(client).await {
        Ok(windows) => windows,
        Err(_) => return,
    };
    if !state.undo_record_valid(&record, &windows) {
        return;
    }
    if !plan::grouping_preserved(&record.before, &record.after) {
        return;
    }
    state.forget_layout();
    let width_restores: Vec<(u64, Width)> = match record.kind {
        UndoKind::Move => Vec::new(),
        UndoKind::Split => {
            plan::changed_width_restores(&record.before, &record.after, &record.affected_ids)
                .into_iter()
                .map(|(id, share)| (id, Width::Share(share)))
                .collect()
        }
        UndoKind::SplitRight { client_widths } => client_widths
            .into_iter()
            .filter(|r| r.before != r.after)
            .map(|r| (r.id, Width::Client(r.before)))
            .collect(),
    };
    let initial_focus = plan::focused_window_id(&windows);
    let mut initial_widths = BTreeMap::new();
    for &(id, width) in &width_restores {
        let current = match width {
            Width::Client(_) => Width::Client(windows[&id].layout.window_size.0),
            Width::Share(_) => {
                let Some(share) = window_width_share(&windows, state, id) else {
                    return;
                };
                Width::Share(share)
            }
        };
        initial_widths.insert(id, current);
    }
    let mut latest = windows;
    let mut last_owned_focus: Option<u64> = None;

    if !record.moved_members.is_empty() {
        let Some(original_index) = record.moved_original_index else {
            return;
        };
        let Some((workspace_id, _)) =
            record
                .before
                .workspaces
                .iter()
                .find_map(|(workspace_id, snap)| {
                    snap.columns
                        .iter()
                        .find(|column| column.members == record.moved_members)
                        .map(|_| (*workspace_id, ()))
                })
        else {
            return;
        };
        let Some(current_column) = plan::tiled_columns(&latest, workspace_id)
            .into_iter()
            .find(|column| column.ids() == record.moved_members)
        else {
            return;
        };
        if current_column.index != original_index {
            let Some(representative) = record.moved_members.first().copied() else {
                return;
            };
            let expected = column_signature(&latest, workspace_id);
            if !matches!(
                focus_and_confirm(client, representative, workspace_id, &expected).await,
                FocusCheck::Confirmed(_)
            ) {
                return;
            }
            last_owned_focus = Some(representative);
            if client
                .action(Action::MoveColumnToIndex {
                    index: original_index,
                })
                .await
                .is_err()
            {
                return;
            }
            latest = match fresh_windows(client).await {
                Ok(windows) => windows,
                Err(_) => return,
            };
            let Some(restored_column) = plan::tiled_columns(&latest, workspace_id)
                .into_iter()
                .find(|column| column.index == original_index)
            else {
                return;
            };
            if restored_column.ids() != record.moved_members
                || plan::focused_window_id(&latest) != Some(representative)
            {
                return;
            }
        }
    }
    if !order_matches_before(&latest, &record.before) {
        return;
    }
    let expected_undo_focus = last_owned_focus.or(initial_focus);
    for (window_id, width) in &width_restores {
        latest = match fresh_windows(client).await {
            Ok(windows) => windows,
            Err(_) => return,
        };
        if !order_matches_before(&latest, &record.before) {
            return;
        }
        if plan::focused_window_id(&latest) != expected_undo_focus {
            return;
        }
        let Some(window) = latest.get(window_id) else {
            return;
        };
        if plan::tiled_pos(window).is_none() {
            return;
        }
        if !initial_widths[window_id].matches(&latest, state, *window_id) {
            if let Some(owned) = last_owned_focus {
                let _ =
                    restore_undo_owned_focus(client, owned, record.before.focus, &record.before)
                        .await;
            }
            return;
        }
        let change = width.change();
        if client
            .action(Action::SetWindowWidth {
                id: Some(*window_id),
                change,
            })
            .await
            .is_err()
        {
            if let Some(owned) = last_owned_focus {
                let _ =
                    restore_undo_owned_focus(client, owned, record.before.focus, &record.before)
                        .await;
            }
            return;
        }
    }
    let mut final_windows = if width_restores.is_empty() {
        let windows = match fresh_windows(client).await {
            Ok(windows) => windows,
            Err(_) => return,
        };
        if !order_matches_before(&windows, &record.before) {
            return;
        }
        windows
    } else {
        let expected_focus = last_owned_focus.or(initial_focus);
        match wait_undo_widths_settled(
            client,
            state,
            state.epoch,
            &record.before,
            expected_focus,
            &width_restores,
        )
        .await
        {
            SettleOutcome::Verified(windows) => windows,
            SettleOutcome::Timeout(_) => {
                // Leave no undo on timeout; restore the temporary focus only
                // while ownership and order still match.
                if let Some(owned) = last_owned_focus {
                    let _ = restore_undo_owned_focus(
                        client,
                        owned,
                        record.before.focus,
                        &record.before,
                    )
                    .await;
                }
                return;
            }
            SettleOutcome::Conflict => return,
        }
    };
    if let Some(owned) = last_owned_focus {
        let Some(windows) =
            restore_undo_owned_focus(client, owned, record.before.focus, &record.before).await
        else {
            return;
        };
        final_windows = windows;
    }
    state.windows = final_windows;
}

#[derive(Clone, Copy)]
enum MoveEdge {
    Left,
    Right,
    First,
    Last,
}

async fn move_edge(client: &Client, target: &str, edge: MoveEdge, expected_focus: &str) {
    let Some(id) = parse_id(target) else {
        return;
    };
    let Some((windows, original_focus)) = windows_with_expected_focus(client, expected_focus).await
    else {
        return;
    };
    let Some(window) = windows.get(&id) else {
        return;
    };
    let Some((column, _)) = plan::tiled_pos(window) else {
        return;
    };
    let Some(workspace_id) = window.workspace_id else {
        return;
    };
    let columns = plan::tiled_columns(&windows, workspace_id);
    let Some(slot) = columns
        .iter()
        .position(|candidate| candidate.members.iter().any(|(_, member)| *member == id))
    else {
        return;
    };
    let count = columns.len();
    let target_index = match edge {
        MoveEdge::Left => {
            if slot == 0 {
                return;
            }
            columns[slot - 1].index
        }
        MoveEdge::Right => {
            if slot + 1 >= count {
                return;
            }
            columns[slot + 1].index
        }
        MoveEdge::First => {
            if slot == 0 {
                return;
            }
            columns[0].index
        }
        MoveEdge::Last => {
            if slot + 1 >= count {
                return;
            }
            columns[count - 1].index
        }
    };
    if target_index == column {
        return;
    }
    let Some(source_members) = column_ids_at(&windows, workspace_id, column) else {
        return;
    };
    let expected = column_signature(&windows, workspace_id);
    if !matches!(
        focus_and_confirm(client, id, workspace_id, &expected).await,
        FocusCheck::Confirmed(_)
    ) {
        return;
    }
    if client
        .action(Action::MoveColumnToIndex {
            index: target_index,
        })
        .await
        .is_err()
    {
        return;
    }
    let Ok(latest) = fresh_windows(client).await else {
        return;
    };
    if column_ids_at(&latest, workspace_id, target_index).as_deref()
        != Some(source_members.as_slice())
        || plan::focused_window_id(&latest) != Some(id)
    {
        return;
    }
    let _ = restore_owned_focus(client, id, original_focus).await;
}

async fn cycle_rate(client: &Client, state: &mut NiriState, connector: &str) {
    if connector.is_empty() {
        return;
    }
    let outputs = match client.outputs().await {
        Ok(outputs) => plan::outputs_map(outputs),
        Err(_) => return,
    };
    state.apply_outputs(outputs.clone());
    let Some(output) = outputs.get(connector) else {
        return;
    };
    let Some(current) = plan::current_mode(output) else {
        return;
    };
    let rates = plan::rates_at_current_resolution(output);
    let Some(next) = plan::next_rate(current.refresh_rate, &rates) else {
        return;
    };
    let mode = ConfiguredMode {
        width: current.width,
        height: current.height,
        refresh: Some((next as f64) / 1000.0),
    };
    if client.set_output_mode(connector, mode).await.is_ok() {
        let _ = refresh_outputs(client, state).await;
    }
}

async fn set_rate(client: &Client, state: &mut NiriState, target: &str) {
    let Some((connector, rate_text)) = target.rsplit_once(',') else {
        return;
    };
    let connector = connector.trim();
    if connector.is_empty() {
        return;
    }
    let Some(mhz) = parse_id(rate_text) else {
        return;
    };
    let Some(mhz) = u32::try_from(mhz).ok() else {
        return;
    };
    let outputs = match client.outputs().await {
        Ok(outputs) => plan::outputs_map(outputs),
        Err(_) => return,
    };
    state.apply_outputs(outputs.clone());
    let Some(output) = outputs.get(connector) else {
        return;
    };
    if !plan::rate_matches_resolution(output, mhz) {
        return;
    }
    let Some(current) = plan::current_mode(output) else {
        return;
    };
    let mode = ConfiguredMode {
        width: current.width,
        height: current.height,
        refresh: Some((mhz as f64) / 1000.0),
    };
    if client.set_output_mode(connector, mode).await.is_ok() {
        let _ = refresh_outputs(client, state).await;
    }
}

async fn toggle_scratchpad(client: &Client) {
    let workspaces = match fresh_workspaces(client).await {
        Ok(workspaces) => workspaces,
        Err(_) => return,
    };
    if !workspaces
        .values()
        .any(|ws| ws.name.as_deref() == Some(plan::SCRATCHPAD_WORKSPACE))
    {
        let focused_output = workspaces
            .values()
            .find(|ws| ws.is_focused)
            .and_then(|ws| ws.output.clone());
        if let Some(output) = focused_output
            && let Some(idx) = workspaces
                .values()
                .filter(|ws| {
                    ws.output.as_deref() == Some(output.as_str())
                        && ws.name.is_none()
                        && ws.active_window_id.is_none()
                })
                .map(|ws| ws.idx)
                .max()
        {
            let _ = client
                .action(Action::SetWorkspaceName {
                    name: plan::SCRATCHPAD_WORKSPACE.to_string(),
                    workspace: Some(WorkspaceReferenceArg::Index(idx)),
                })
                .await;
        }
    }

    let windows = match fresh_windows(client).await {
        Ok(windows) => windows,
        Err(_) => return,
    };
    let existing = windows
        .values()
        .filter(|window| window.app_id.as_deref() == Some(plan::SCRATCHPAD_APP_ID))
        .min_by_key(|window| window.id)
        .cloned();
    if let Some(window) = existing {
        if window.is_focused {
            let _ = client.action(Action::FocusWindowPrevious {}).await;
            return;
        }
        if let Ok(workspaces) = fresh_workspaces(client).await
            && let Some(terminal) = workspaces
                .values()
                .find(|ws| ws.name.as_deref() == Some(plan::SCRATCHPAD_WORKSPACE))
            && window.workspace_id != Some(terminal.id)
        {
            let _ = client
                .action(Action::MoveWindowToWorkspace {
                    window_id: Some(window.id),
                    reference: WorkspaceReferenceArg::Id(terminal.id),
                    focus: false,
                })
                .await;
        }
        if act(client, Action::FocusWindow { id: window.id }).await {
            return;
        }
    }

    let ghostty = std::env::var_os("HOME")
        .map(|home| {
            PathBuf::from(home)
                .join(".local/bin/ghostty")
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| "ghostty".to_string());
    let command = vec![ghostty, format!("--class={}", plan::SCRATCHPAD_APP_ID)];
    if !act(client, Action::Spawn { command }).await {
        return;
    }
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let Ok(windows) = fresh_windows(client).await else {
            break;
        };
        if let Some(window) = windows
            .values()
            .filter(|window| window.app_id.as_deref() == Some(plan::SCRATCHPAD_APP_ID))
            .min_by_key(|window| window.id)
        {
            let _ = client.action(Action::FocusWindow { id: window.id }).await;
            break;
        }
    }
}

#[allow(dead_code)]
fn _keep_outputs(_: &Outputs) {}
