//! Pure layout and display planning. No IPC or GPUI types are used here.

use niri_ipc::{Mode, Output, Window, Workspace};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub type Windows = BTreeMap<u64, Window>;
pub type Workspaces = BTreeMap<u64, Workspace>;
pub type Outputs = BTreeMap<String, Output>;

pub const HIDDEN_APP_IDS: [&str; 2] = ["niri.f1.ghostty", "xwaylandvideobridge"];
pub const SCRATCHPAD_APP_ID: &str = "niri.f1.ghostty";
pub const SCRATCHPAD_WORKSPACE: &str = "terminal";
pub const WIDTH_TOLERANCE: f64 = 0.01;

pub fn windows_map(windows: Vec<Window>) -> Windows {
    windows.into_iter().map(|w| (w.id, w)).collect()
}

pub fn workspaces_map(workspaces: Vec<Workspace>) -> Workspaces {
    workspaces.into_iter().map(|w| (w.id, w)).collect()
}

pub fn outputs_map(outputs: HashMap<String, Output>) -> Outputs {
    outputs.into_iter().collect()
}

pub fn is_hidden(app_id: Option<&str>, extra: &[String]) -> bool {
    let Some(app_id) = app_id else {
        return false;
    };
    HIDDEN_APP_IDS.contains(&app_id) || extra.iter().any(|hidden| hidden == app_id)
}

/// A tiled window's (column, tile) position, both 1-based in Niri.
pub fn tiled_pos(window: &Window) -> Option<(usize, usize)> {
    if window.is_floating || window.workspace_id.is_none() {
        return None;
    }
    window.layout.pos_in_scrolling_layout
}

pub fn focused_window_id(windows: &Windows) -> Option<u64> {
    windows
        .values()
        .filter(|w| w.is_focused)
        .map(|w| w.id)
        .min()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnInfo {
    pub index: usize,
    pub members: Vec<(usize, u64)>,
}

impl ColumnInfo {
    pub fn ids(&self) -> Vec<u64> {
        self.members.iter().map(|(_, id)| *id).collect()
    }
}

/// Tiled columns of a workspace, ordered by Niri's 1-based column index.
pub fn tiled_columns(windows: &Windows, workspace_id: u64) -> Vec<ColumnInfo> {
    let mut by_col: BTreeMap<usize, Vec<(usize, u64)>> = BTreeMap::new();
    for window in windows.values() {
        if window.workspace_id != Some(workspace_id) {
            continue;
        }
        let Some((col, tile)) = tiled_pos(window) else {
            continue;
        };
        by_col.entry(col).or_default().push((tile, window.id));
    }
    by_col
        .into_iter()
        .map(|(index, mut members)| {
            members.sort_by_key(|(tile, id)| (*tile, *id));
            ColumnInfo { index, members }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WidthStep {
    SetProportion(f64),
    MaximizeToEdges,
}

pub fn width_share(window: &Window, output_width: f64) -> Option<f64> {
    if window.is_floating || output_width <= 0.0 || !output_width.is_finite() {
        return None;
    }
    Some(window.layout.tile_size.0 / output_width)
}

/// Mirrors `cycle-width.py`: >=75% -> half, >42% -> third, otherwise maximize.
pub fn width_cycle_step(window: &Window, output_width: f64) -> Result<WidthStep, &'static str> {
    if window.is_floating {
        return Err("Width cycling is unavailable for floating windows");
    }
    let Some(share) = width_share(window, output_width) else {
        return Err("Window has no usable width");
    };
    if share >= 0.75 {
        Ok(WidthStep::SetProportion(50.0))
    } else if share > 0.42 {
        Ok(WidthStep::SetProportion(33.333))
    } else {
        Ok(WidthStep::MaximizeToEdges)
    }
}

/// Logical width of the output showing the workspace, with the same fallback as
/// `cycle-width.py`: the widest logical output.
pub fn output_width_for_window(
    window: &Window,
    workspaces: &Workspaces,
    outputs: &Outputs,
) -> Option<f64> {
    let output_name = window
        .workspace_id
        .and_then(|id| workspaces.get(&id))
        .and_then(|ws| ws.output.as_deref());
    if let Some(width) = output_name
        .and_then(|name| outputs.get(name))
        .and_then(|o| o.logical)
        .map(|l| l.width as f64)
        .filter(|w| *w > 0.0)
    {
        return Some(width);
    }
    outputs
        .values()
        .filter_map(|o| o.logical)
        .map(|l| l.width as f64)
        .filter(|w| *w > 0.0)
        .fold(None, |best: Option<f64>, w| {
            Some(best.map_or(w, |b| b.max(w)))
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitDirection {
    Next,
    Previous,
}

/// Ordered `(left, right)` pair for splitting the focused window with a chosen
/// partner on the same workspace, preserving their current left-to-right order.
pub fn split_pair_for_partner(
    windows: &Windows,
    focused_id: u64,
    partner_id: u64,
) -> Result<(u64, u64), &'static str> {
    if focused_id == partner_id {
        return Err("Choose another window to split with");
    }
    let focused = windows
        .get(&focused_id)
        .ok_or("The focused window is no longer available")?;
    let partner = windows
        .get(&partner_id)
        .ok_or("The chosen window is no longer available")?;
    if focused.is_floating || partner.is_floating {
        return Err("Floating windows cannot be split");
    }
    let Some(fpos) = tiled_pos(focused) else {
        return Err("The focused window is not in a tiled column");
    };
    let Some(ppos) = tiled_pos(partner) else {
        return Err("The chosen window is not in a tiled column");
    };
    if focused.workspace_id != partner.workspace_id {
        return Err("Both windows must be on the same workspace");
    }
    if (ppos, partner_id) < (fpos, focused_id) {
        Ok((partner_id, focused_id))
    } else {
        Ok((focused_id, partner_id))
    }
}

/// Picks the next/previous pair in layout order, following `split-columns.py`.
pub fn split_neighbor_pair(
    windows: &Windows,
    focused_id: u64,
    direction: SplitDirection,
) -> Option<(u64, u64)> {
    let focused = windows.get(&focused_id)?;
    if focused.is_floating {
        return None;
    }
    let workspace_id = focused.workspace_id?;
    let mut layout: Vec<(Option<(usize, usize)>, u64)> = windows
        .values()
        .filter(|w| w.workspace_id == Some(workspace_id))
        .filter_map(|w| {
            let pos = tiled_pos(w);
            pos.map(|p| (Some(p), w.id))
        })
        .collect();
    layout.sort_by_key(|(pos, id)| (*pos, *id));
    let ids: Vec<u64> = layout.into_iter().map(|(_, id)| id).collect();
    let index = ids.iter().position(|id| *id == focused_id)?;
    let start = match direction {
        SplitDirection::Next => index,
        SplitDirection::Previous => index.checked_sub(1)?,
    };
    if start + 1 >= ids.len() {
        return None;
    }
    Some((ids[start], ids[start + 1]))
}

/// Final 1-based index for the chosen window's column when splitting from the
/// focused window's column as the anchor. The focused column keeps its
/// position; the chosen column lands immediately to its left or right.
pub fn split_target_index(focused_column: usize, chosen_column: usize) -> Option<usize> {
    if chosen_column < focused_column {
        focused_column.checked_sub(1)
    } else if chosen_column > focused_column {
        Some(focused_column + 1)
    } else {
        None
    }
}

/// Widths that must be restored by ID for an undo, limited to columns touched
/// by the operation that actually changed width between the snapshots.
pub fn changed_width_restores(
    before: &LayoutSnap,
    after: &LayoutSnap,
    affected_ids: &[u64],
    tolerance: f64,
) -> Vec<(u64, f64)> {
    let affected: BTreeSet<u64> = affected_ids.iter().copied().collect();
    let mut restores = Vec::new();
    for (workspace_id, before_ws) in &before.workspaces {
        let Some(after_ws) = after.workspaces.get(workspace_id) else {
            continue;
        };
        for before_col in &before_ws.columns {
            if !before_col.members.iter().any(|id| affected.contains(id)) {
                continue;
            }
            let Some(share) = before_col.width else {
                continue;
            };
            let Some(after_col) = after_ws
                .columns
                .iter()
                .find(|column| column.members == before_col.members)
            else {
                continue;
            };
            let changed = match after_col.width {
                Some(after_share) => (share - after_share).abs() > tolerance,
                None => true,
            };
            if changed && let Some(id) = before_col.members.first() {
                restores.push((*id, share));
            }
        }
    }
    restores
}

/// Final 1-based index for moving `source_col` immediately before/after
/// `dest_col`. `None` if both are already the same column.
pub fn move_target_index(source_col: usize, dest_col: usize, after: bool) -> Option<usize> {
    if source_col == dest_col {
        return None;
    }
    if after {
        Some(if source_col > dest_col {
            dest_col + 1
        } else {
            dest_col
        })
    } else {
        Some(if source_col < dest_col {
            dest_col - 1
        } else {
            dest_col
        })
    }
}

pub fn current_mode(output: &Output) -> Option<Mode> {
    output
        .current_mode
        .and_then(|idx| output.modes.get(idx))
        .copied()
}

/// Advertised refresh rates (millihertz) at the current resolution, sorted.
pub fn rates_at_current_resolution(output: &Output) -> Vec<u32> {
    let Some(current) = current_mode(output) else {
        return Vec::new();
    };
    let mut rates: BTreeSet<u32> = BTreeSet::new();
    for mode in &output.modes {
        if mode.width == current.width && mode.height == current.height {
            rates.insert(mode.refresh_rate);
        }
    }
    rates.into_iter().collect()
}

/// Next higher advertised rate, wrapping to the lowest.
pub fn next_rate(current_mhz: u32, rates: &[u32]) -> Option<u32> {
    if rates.is_empty() {
        return None;
    }
    rates
        .iter()
        .copied()
        .find(|rate| *rate > current_mhz)
        .or_else(|| rates.first().copied())
}

pub fn round_hz(mhz: u32) -> u32 {
    ((mhz as f64) / 1000.0).round() as u32
}

pub fn rate_matches_resolution(output: &Output, mhz: u32) -> bool {
    let Some(current) = current_mode(output) else {
        return false;
    };
    output
        .modes
        .iter()
        .any(|m| m.width == current.width && m.height == current.height && m.refresh_rate == mhz)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnSnap {
    pub members: Vec<u64>,
    pub width: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceSnap {
    pub id: u64,
    pub columns: Vec<ColumnSnap>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutSnap {
    pub workspaces: BTreeMap<u64, WorkspaceSnap>,
    pub focus: Option<u64>,
}

fn workspace_output_width(
    workspace_id: u64,
    workspaces: &Workspaces,
    outputs: &Outputs,
) -> Option<f64> {
    let output_name = workspaces.get(&workspace_id)?.output.as_deref()?;
    outputs
        .get(output_name)?
        .logical
        .map(|l| l.width as f64)
        .filter(|w| *w > 0.0)
}

pub fn workspace_snap(
    windows: &Windows,
    workspaces: &Workspaces,
    outputs: &Outputs,
    workspace_id: u64,
) -> WorkspaceSnap {
    let output_width = workspace_output_width(workspace_id, workspaces, outputs);
    let columns = tiled_columns(windows, workspace_id)
        .into_iter()
        .map(|column| {
            let width = output_width.and_then(|out_width| {
                column
                    .members
                    .iter()
                    .find_map(|(_, id)| windows.get(id))
                    .and_then(|w| width_share(w, out_width))
            });
            ColumnSnap {
                members: column.ids(),
                width,
            }
        })
        .collect();
    WorkspaceSnap {
        id: workspace_id,
        columns,
    }
}

pub fn layout_snap(
    windows: &Windows,
    workspaces: &Workspaces,
    outputs: &Outputs,
    workspace_ids: &[u64],
) -> LayoutSnap {
    let mut map = BTreeMap::new();
    for id in workspace_ids {
        map.insert(*id, workspace_snap(windows, workspaces, outputs, *id));
    }
    LayoutSnap {
        workspaces: map,
        focus: focused_window_id(windows),
    }
}

fn widths_close(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => (x - y).abs() <= WIDTH_TOLERANCE,
        (None, None) => true,
        _ => false,
    }
}

pub fn column_snaps_match(a: &ColumnSnap, b: &ColumnSnap) -> bool {
    a.members == b.members && widths_close(a.width, b.width)
}

pub fn workspace_snaps_match(a: &WorkspaceSnap, b: &WorkspaceSnap) -> bool {
    a.id == b.id
        && a.columns.len() == b.columns.len()
        && a.columns
            .iter()
            .zip(&b.columns)
            .all(|(x, y)| column_snaps_match(x, y))
}

pub fn layout_snaps_match(actual: &LayoutSnap, expected: &LayoutSnap, ignore_focus: bool) -> bool {
    if !ignore_focus && actual.focus != expected.focus {
        return false;
    }
    actual.workspaces.len() == expected.workspaces.len()
        && expected.workspaces.iter().all(|(id, exp)| {
            actual
                .workspaces
                .get(id)
                .is_some_and(|act| workspace_snaps_match(act, exp))
        })
}

/// Grouping can only be restored cheaply when no column was split or merged.
pub fn grouping_preserved(before: &LayoutSnap, after: &LayoutSnap) -> bool {
    if before.workspaces.len() != after.workspaces.len() {
        return false;
    }
    before.workspaces.iter().all(|(id, b)| {
        let Some(a) = after.workspaces.get(id) else {
            return false;
        };
        let mut b_cols: Vec<&[u64]> = b.columns.iter().map(|c| c.members.as_slice()).collect();
        let mut a_cols: Vec<&[u64]> = a.columns.iter().map(|c| c.members.as_slice()).collect();
        b_cols.sort_unstable();
        a_cols.sort_unstable();
        b_cols == a_cols
    })
}

/// Full column order expected after moving one column to a 1-based final
/// index, derived from the pre-move layout signature.
pub fn expected_after_column_move(
    columns: &[(usize, Vec<u64>)],
    moved_members: &[u64],
    target_index: usize,
) -> Option<Vec<(usize, Vec<u64>)>> {
    let slot = columns
        .iter()
        .position(|(_, members)| members.as_slice() == moved_members)?;
    let mut ordered: Vec<Vec<u64>> = columns.iter().map(|(_, members)| members.clone()).collect();
    let moved = ordered.remove(slot);
    let insert = target_index.checked_sub(1)?.min(ordered.len());
    ordered.insert(insert, moved);
    Some(
        ordered
            .into_iter()
            .enumerate()
            .map(|(slot, members)| (slot + 1, members))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use niri_ipc::{
        Cast, CastKind, CastTarget, LogicalOutput, Mode, Output, Timestamp, Transform, Window,
        WindowLayout, Workspace,
    };

    fn layout(col: usize, tile: usize) -> WindowLayout {
        WindowLayout {
            pos_in_scrolling_layout: Some((col, tile)),
            tile_size: (500.0, 900.0),
            window_size: (500, 900),
            tile_pos_in_workspace_view: None,
            window_offset_in_tile: (0.0, 0.0),
        }
    }

    pub(crate) fn win(id: u64, ws: u64, col: usize, tile: usize) -> Window {
        Window {
            id,
            title: Some(format!("Window {id}")),
            app_id: Some("app".into()),
            pid: Some(1),
            workspace_id: Some(ws),
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            layout: layout(col, tile),
            focus_timestamp: None::<Timestamp>,
        }
    }

    fn float(id: u64, ws: u64) -> Window {
        let mut w = win(id, ws, 1, 1);
        w.is_floating = true;
        w.layout.pos_in_scrolling_layout = None;
        w
    }

    fn ws(id: u64, idx: u8, output: &str) -> Workspace {
        Workspace {
            id,
            idx,
            name: None,
            output: Some(output.to_string()),
            is_urgent: false,
            is_active: idx == 1,
            is_focused: idx == 1,
            active_window_id: None,
        }
    }

    pub(crate) fn output(name: &str, width: u32) -> Output {
        Output {
            name: name.to_string(),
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
                Mode {
                    width: 1280,
                    height: 720,
                    refresh_rate: 90000,
                    is_preferred: false,
                },
            ],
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

    #[test]
    fn width_cycle_thresholds_match_reference_script() {
        let mut w = win(1, 1, 1, 1);
        w.layout.tile_size.0 = 750.0;
        assert_eq!(
            width_cycle_step(&w, 1000.0),
            Ok(WidthStep::SetProportion(50.0))
        );
        w.layout.tile_size.0 = 749.0;
        assert_eq!(
            width_cycle_step(&w, 1000.0),
            Ok(WidthStep::SetProportion(33.333))
        );
        w.layout.tile_size.0 = 421.0;
        assert_eq!(
            width_cycle_step(&w, 1000.0),
            Ok(WidthStep::SetProportion(33.333))
        );
        w.layout.tile_size.0 = 420.0;
        assert_eq!(width_cycle_step(&w, 1000.0), Ok(WidthStep::MaximizeToEdges));
        let mut f = float(2, 1);
        assert!(width_cycle_step(&f, 1000.0).is_err());
        f.is_floating = false;
        f.layout.pos_in_scrolling_layout = Some((1, 1));
        assert!(width_cycle_step(&f, 0.0).is_err());
    }

    #[test]
    fn output_width_uses_window_workspace_then_widest_output() {
        let mut outputs = Outputs::new();
        outputs.insert("DP-1".into(), output("DP-1", 2000));
        outputs.insert("eDP-1".into(), output("eDP-1", 1000));
        let mut workspaces = Workspaces::new();
        workspaces.insert(5, ws(5, 1, "eDP-1"));
        workspaces.insert(6, ws(6, 1, "DP-1"));
        let mut w = win(1, 5, 1, 1);
        assert_eq!(
            output_width_for_window(&w, &workspaces, &outputs),
            Some(1000.0)
        );
        w.workspace_id = Some(99);
        assert_eq!(
            output_width_for_window(&w, &workspaces, &outputs),
            Some(2000.0)
        );
        assert_eq!(
            output_width_for_window(&w, &workspaces, &Outputs::new()),
            None
        );
    }

    #[test]
    fn split_pair_preserves_layout_order_and_rejects_invalid() {
        let mut windows = Windows::new();
        windows.insert(1, win(1, 10, 1, 1)); // Editor
        windows.insert(2, win(2, 10, 2, 1)); // Files
        windows.insert(3, win(3, 10, 3, 1)); // Browser
        windows.insert(4, win(4, 10, 4, 1)); // Terminal
        assert_eq!(split_pair_for_partner(&windows, 1, 3), Ok((1, 3)));
        assert_eq!(split_pair_for_partner(&windows, 3, 1), Ok((1, 3)));
        assert!(split_pair_for_partner(&windows, 1, 1).is_err());

        let mut floaty = win(9, 10, 0, 0);
        floaty.is_floating = true;
        floaty.layout.pos_in_scrolling_layout = None;
        windows.insert(9, floaty);
        assert!(split_pair_for_partner(&windows, 1, 9).is_err());

        let mut elsewhere = win(8, 11, 1, 1);
        elsewhere.is_floating = false;
        windows.insert(8, elsewhere);
        assert!(split_pair_for_partner(&windows, 1, 8).is_err());
    }

    #[test]
    fn split_neighbors_use_layout_order_including_stacks() {
        let mut windows = Windows::new();
        windows.insert(1, win(1, 10, 1, 2)); // top stack member
        windows.insert(2, win(2, 10, 1, 1)); // bottom stack member
        windows.insert(3, win(3, 10, 2, 1));
        windows.insert(4, win(4, 10, 3, 1));
        assert_eq!(
            split_neighbor_pair(&windows, 2, SplitDirection::Next),
            Some((2, 1))
        );
        assert_eq!(
            split_neighbor_pair(&windows, 1, SplitDirection::Next),
            Some((1, 3))
        );
        assert_eq!(
            split_neighbor_pair(&windows, 3, SplitDirection::Previous),
            Some((1, 3))
        );
        assert_eq!(split_neighbor_pair(&windows, 4, SplitDirection::Next), None);
        assert_eq!(
            split_neighbor_pair(&windows, 2, SplitDirection::Previous),
            None
        );
    }

    #[test]
    fn split_destination_and_move_index_math() {
        // moving right
        assert_eq!(move_target_index(1, 3, true), Some(3)); // [A,B,C] A after C -> [B,C,A]
        assert_eq!(move_target_index(3, 1, true), Some(2)); // [A,B,C] C after A -> [A,C,B]
        // moving left
        assert_eq!(move_target_index(3, 1, false), Some(1)); // C before A -> [C,A,B]
        assert_eq!(move_target_index(1, 3, false), Some(2)); // A before C -> [B,A,C]
        assert_eq!(move_target_index(2, 1, true), Some(2)); // already after
        assert_eq!(move_target_index(1, 2, false), Some(1)); // already before
        assert_eq!(move_target_index(2, 2, true), None);
        assert_eq!(move_target_index(2, 2, false), None);
    }

    #[test]
    fn refresh_rate_helpers_follow_current_resolution() {
        let out = output("eDP-1", 1000);
        assert_eq!(rates_at_current_resolution(&out), vec![60000, 120000]);
        assert_eq!(next_rate(60000, &[60000, 120000]), Some(120000));
        assert_eq!(next_rate(120000, &[60000, 120000]), Some(60000));
        assert_eq!(next_rate(10, &[]), None);
        assert_eq!(round_hz(59940), 60);
        assert_eq!(round_hz(119880), 120);
        assert_eq!(round_hz(90000), 90);
        assert!(rate_matches_resolution(&out, 120000));
        assert!(!rate_matches_resolution(&out, 90000));
    }

    #[test]
    fn snapshots_detect_order_width_and_grouping_changes() {
        let mut outputs = Outputs::new();
        outputs.insert("eDP-1".into(), output("eDP-1", 1000));
        let mut workspaces = Workspaces::new();
        workspaces.insert(10, ws(10, 1, "eDP-1"));
        let mut windows = Windows::new();
        let mut a = win(1, 10, 1, 1);
        a.layout.tile_size.0 = 500.0;
        let mut b = win(2, 10, 2, 1);
        b.layout.tile_size.0 = 500.0;
        windows.insert(1, a);
        windows.insert(2, b);
        windows.get_mut(&1).unwrap().is_focused = true;
        let snap = layout_snap(&windows, &workspaces, &outputs, &[10]);
        assert_eq!(snap.workspaces[&10].columns[0].width, Some(0.5));
        assert_eq!(snap.workspaces[&10].columns[1].width, Some(0.5));
        assert_eq!(snap.focus, Some(1));

        let mut after = snap.clone();
        after.workspaces.get_mut(&10).unwrap().columns.swap(0, 1);
        assert!(!layout_snaps_match(&snap, &after, true));
        assert!(grouping_preserved(&snap, &after));

        let mut merged = after.clone();
        merged.workspaces.get_mut(&10).unwrap().columns = vec![ColumnSnap {
            members: vec![2, 1],
            width: Some(0.5),
        }];
        assert!(!grouping_preserved(&snap, &merged));

        let columns = vec![(1, vec![1]), (2, vec![2]), (3, vec![3]), (4, vec![4])];
        // A D B C: D moved from index 4 to final index 2.
        assert_eq!(
            expected_after_column_move(&columns, &[4], 2),
            Some(vec![(1, vec![1]), (2, vec![4]), (3, vec![2]), (4, vec![3])])
        );
        // Reverse nonadjacent: A chosen from index 1 to final index 3 -> B C A D.
        assert_eq!(
            expected_after_column_move(&columns, &[1], 3),
            Some(vec![(1, vec![2]), (2, vec![3]), (3, vec![1]), (4, vec![4])])
        );
    }

    #[test]
    fn split_anchor_math_handles_both_directions() {
        // A B C D, A focused, D chosen -> A D B C (D at index 2).
        assert_eq!(split_target_index(1, 4), Some(2));
        // A B C D, D focused, A chosen -> B C A D (A at index 3).
        assert_eq!(split_target_index(4, 1), Some(3));
        assert_eq!(split_target_index(2, 4), Some(3));
        assert_eq!(split_target_index(3, 1), Some(2));
        assert_eq!(split_target_index(2, 2), None);
    }

    #[test]
    fn changed_width_restores_only_differing_columns() {
        let mut outputs = Outputs::new();
        outputs.insert("eDP-1".into(), output("eDP-1", 1000));
        let mut workspaces = Workspaces::new();
        workspaces.insert(10, ws(10, 1, "eDP-1"));
        let mut windows = Windows::new();
        let mut a = win(1, 10, 1, 1);
        a.layout.tile_size.0 = 1000.0;
        let mut b = win(2, 10, 2, 1);
        b.layout.tile_size.0 = 1000.0;
        windows.insert(1, a);
        windows.insert(2, b);
        let before = layout_snap(&windows, &workspaces, &outputs, &[10]);
        // Width changes on column 1 only.
        windows.get_mut(&1).unwrap().layout.tile_size.0 = 500.0;
        let after = layout_snap(&windows, &workspaces, &outputs, &[10]);
        assert_eq!(
            changed_width_restores(&before, &after, &[1], WIDTH_TOLERANCE),
            vec![(1, 1.0)]
        );
        // An unrelated column's concurrent resize is not restored.
        windows.get_mut(&2).unwrap().layout.tile_size.0 = 250.0;
        let after_unrelated = layout_snap(&windows, &workspaces, &outputs, &[10]);
        assert_eq!(
            changed_width_restores(&before, &after_unrelated, &[1], WIDTH_TOLERANCE),
            vec![(1, 1.0)]
        );
        // Pure order change records no width restores.
        let snap_a = layout_snap(&windows, &workspaces, &outputs, &[10]);
        windows.get_mut(&1).unwrap().layout.pos_in_scrolling_layout = Some((2, 1));
        windows.get_mut(&2).unwrap().layout.pos_in_scrolling_layout = Some((1, 1));
        let snap_b = layout_snap(&windows, &workspaces, &outputs, &[10]);
        assert!(changed_width_restores(&snap_a, &snap_b, &[1, 2], WIDTH_TOLERANCE).is_empty());
    }

    #[test]
    fn hidden_app_ids_and_extra_config() {
        assert!(is_hidden(Some("niri.f1.ghostty"), &[]));
        assert!(is_hidden(Some("xwaylandvideobridge"), &[]));
        assert!(!is_hidden(Some("com.mitchellh.ghostty"), &[]));
        assert!(is_hidden(Some("hidden.app"), &["hidden.app".to_string()]));
        assert!(!is_hidden(None, &[]));
    }

    #[allow(dead_code)]
    fn _types_reference(_: Cast, _: CastKind, _: CastTarget) {}
}
