//! Translate Sway's container tree into the bar's display order.
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Default, Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub(super) struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Default, Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub(super) struct Mode {
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
}

#[derive(Default, Debug, Clone, Deserialize)]
pub(super) struct Output {
    pub name: String,
    pub rect: Rect,
    pub current_workspace: Option<String>,
    pub current_mode: Option<Mode>,
    #[serde(default)]
    pub modes: Vec<Mode>,
    pub active: bool,
    pub focused: bool,
}

#[derive(Default, Debug, Clone)]
pub(super) struct Workspace {
    pub id: u64,
    pub name: String,
    pub output: String,
    pub active_window: Option<u64>,
    pub rect: Rect,
}

#[derive(Default, Debug, Clone)]
pub(super) struct Window {
    pub id: u64,
    pub workspace: u64,
    pub title: String,
    pub app_id: String,
    pub rect: Rect,
    pub floating: bool,
    pub urgent: bool,
    pub fullscreen: bool,
}

#[derive(Default, Debug, Clone)]
pub(super) struct Layout {
    pub outputs: Vec<Output>,
    pub workspaces: Vec<Workspace>,
    pub windows: Vec<Window>,
    pub focused: Option<u64>,
    pub marks: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Node {
    id: u64,
    #[serde(rename = "type")]
    kind: String,
    name: Option<String>,
    rect: Rect,
    #[serde(default)]
    nodes: Vec<Node>,
    #[serde(default)]
    floating_nodes: Vec<Node>,
    #[serde(default)]
    marks: Vec<String>,
    #[serde(default)]
    focus: Vec<u64>,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    urgent: bool,
    #[serde(default)]
    fullscreen_mode: u8,
    app_id: Option<String>,
    window_properties: Option<X11>,
    pid: Option<i64>,
    shell: Option<String>,
}

#[derive(Deserialize)]
struct X11 {
    class: Option<String>,
    instance: Option<String>,
}

impl Node {
    fn children(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter().chain(&self.floating_nodes)
    }

    fn collect_marks(&self, marks: &mut BTreeSet<String>) {
        marks.extend(self.marks.iter().cloned());
        for node in self.children() {
            node.collect_marks(marks);
        }
    }

    fn is_window(&self) -> bool {
        matches!(self.kind.as_str(), "con" | "floating_con")
            && (self.pid.is_some()
                || self.shell.is_some()
                || self.app_id.is_some()
                || self.window_properties.is_some())
    }

    // Sway gives focus history as immediate child IDs. Follow the selected
    // branch through split, stacked and tabbed containers to a leaf.
    fn active_leaf(&self) -> Option<u64> {
        if self.is_window() {
            return Some(self.id);
        }
        let selected = *self.focus.first()?;
        self.children().find(|c| c.id == selected)?.active_leaf()
    }

    fn append_windows(&self, layout: &mut Layout, workspace: u64, floating: bool) {
        let floating = floating || self.kind == "floating_con";
        if self.is_window() {
            let x11 = self.window_properties.as_ref();
            let app_id = self
                .app_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| x11?.class.as_deref())
                .or_else(|| x11?.instance.as_deref())
                .unwrap_or_default();
            if self.focused {
                layout.focused = Some(self.id);
            }
            layout.windows.push(Window {
                id: self.id,
                workspace,
                title: self
                    .name
                    .as_deref()
                    .unwrap_or_default()
                    .chars()
                    .take(512)
                    .collect(),
                app_id: app_id.chars().take(256).collect(),
                rect: self.rect,
                floating,
                urgent: self.urgent,
                fullscreen: self.fullscreen_mode != 0,
            });
            return;
        }
        for child in &self.nodes {
            child.append_windows(layout, workspace, floating);
        }
        for child in &self.floating_nodes {
            child.append_windows(layout, workspace, true);
        }
    }
}

impl Layout {
    pub(super) fn parse(tree: Value, outputs: Value) -> Result<Self> {
        let root: Node = serde_json::from_value(tree)?;
        ensure!(root.kind == "root", "Expected a Sway tree");
        // Inactive connectors lack active-only fields such as `focused`.
        // Filter them before decoding to keep connected outputs usable.
        let Value::Array(outputs) = outputs else {
            anyhow::bail!("Expected Sway output list");
        };
        let outputs = outputs
            .into_iter()
            .filter(|value| value["active"] == true)
            .map(serde_json::from_value::<Output>)
            .collect::<Result<Vec<_>, _>>()?;
        let mut layout = Self {
            outputs: outputs.into_iter().filter(|o| o.name != "__i3").collect(),
            ..Self::default()
        };
        // Even a scratchpad or inactive workspace can own a mark.
        root.collect_marks(&mut layout.marks);
        let mut active = None;
        for output in &root.nodes {
            let Some(name) = output.name.as_deref() else {
                continue;
            };
            if output.kind != "output" || !layout.outputs.iter().any(|o| o.name == name) {
                continue;
            }
            for ws in output.nodes.iter().filter(|n| n.kind == "workspace") {
                let Some(workspace) = ws.name.as_ref() else {
                    continue;
                };
                let active_window = ws.active_leaf();
                if layout.outputs.iter().any(|o| {
                    o.focused && o.name == name && o.current_workspace.as_ref() == Some(workspace)
                }) {
                    active = active_window;
                }
                layout.workspaces.push(Workspace {
                    id: ws.id,
                    output: name.to_owned(),
                    active_window,
                    name: workspace.clone(),
                    rect: ws.rect,
                });
                ws.append_windows(&mut layout, ws.id, false);
            }
        }
        // A layer taking keyboard focus can temporarily remove the focused flag.
        layout.focused = layout.focused.or(active);
        Ok(layout)
    }

    pub(super) fn window(&self, id: u64) -> Option<&Window> {
        self.windows.iter().find(|w| w.id == id)
    }

    pub(super) fn workspace(&self, id: u64) -> Option<&Workspace> {
        self.workspaces.iter().find(|w| w.id == id)
    }

    pub(super) fn on_screen(&self, window: &Window) -> bool {
        self.workspace(window.workspace).is_some_and(|ws| {
            self.outputs
                .iter()
                .any(|o| o.name == ws.output && o.current_workspace.as_ref() == Some(&ws.name))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_tabs_floats_and_inactive_workspaces_are_distinct() {
        let rect = json!({"x":0,"y":30,"width":1280,"height":690});
        let tree = json!({"type":"root","id":1,"rect":rect,"nodes":[
            {"type":"output","id":2,"name":"__i3","rect":rect,"marks":["reserved"]},
            {"type":"output","id":3,"name":"DP-1","rect":rect,"nodes":[
                {"type":"workspace","id":4,"name":"dev","rect":rect,"focus":[5,8],"nodes":[
                    {"type":"con","id":5,"rect":rect,"layout":"tabbed","focus":[7,6],"nodes":[
                        {"type":"con","id":6,"rect":rect,"name":"Hidden tab","app_id":"editor","visible":false},
                        {"type":"con","id":7,"rect":rect,"name":"X","window_properties":{"class":"Legacy"}}
                    ]}
                ],"floating_nodes":[{"type":"floating_con","id":8,"rect":rect,"app_id":"float","urgent":true}]},
                {"type":"workspace","id":9,"name":"other","rect":rect,"nodes":[
                    {"type":"con","id":10,"rect":rect,"app_id":"chat","fullscreen_mode":1}]}
            ]}
        ]});
        let outputs = json!([{"name":"DP-2","active":false,"focused":null},{"name":"DP-1","rect":rect,"active":true,"focused":true,"current_workspace":"dev"}]);
        let layout = Layout::parse(tree, outputs).unwrap();
        assert_eq!(layout.outputs.len(), 1);
        assert!(layout.marks.contains("reserved"));
        assert_eq!(
            layout.windows.iter().map(|w| w.id).collect::<Vec<_>>(),
            [6, 7, 8, 10]
        );
        assert_eq!(layout.focused, Some(7));
        assert_eq!(layout.window(7).unwrap().app_id, "Legacy");
        assert!(layout.window(8).unwrap().floating && layout.window(8).unwrap().urgent);
        assert!(layout.on_screen(layout.window(6).unwrap()));
        assert!(!layout.on_screen(layout.window(10).unwrap()));
        assert!(layout.window(10).unwrap().fullscreen);
    }
}
