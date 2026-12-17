//! A switch is a frozen list of window IDs. Only the release commits focus.
//! Its lifetime never crosses a Sway connection or an opt-out.
use super::tree::Layout;
use crate::model::{Config, SwitchEntry, SwitchPreview};
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Switcher {
    recent: Vec<u64>,
    cycle: Option<Cycle>,
    serial: u64,
}

struct Cycle {
    order: Vec<u64>,
    selected: u64,
}

impl Switcher {
    fn focused(&mut self, id: u64) {
        if self.recent.first() == Some(&id) {
            return;
        }
        self.recent.retain(|&w| w != id);
        self.recent.insert(0, id);
    }

    pub(super) fn refresh(&mut self, layout: &Layout, config: &Config) {
        if !config.sway.workspace_layouts() {
            self.cancel();
            self.recent.clear();
            return;
        }
        let live: HashSet<_> = layout
            .windows
            .iter()
            .filter(|w| w.eligible(&config.hidden_apps))
            .map(|w| w.id)
            .collect();
        self.recent.retain(|id| live.contains(id));
        // A preview takes layer focus. Never promote the presentation fallback.
        if let Some(id) = layout.focused.filter(|id| live.contains(id)) {
            self.focused(id);
        }
        if let Some(cycle) = &mut self.cycle {
            cycle.order.retain(|id| live.contains(id));
            if !live.contains(&cycle.selected) {
                self.cancel();
            }
        }
    }

    pub(super) fn advance(&mut self, layout: &Layout, config: &Config, reverse: bool) {
        self.refresh(layout, config);
        if !config.sway.workspace_layouts() {
            return;
        }
        let (order, current) = if let Some(cycle) = self.cycle.take() {
            (cycle.order, Some(cycle.selected))
        } else {
            self.serial = self.serial.wrapping_add(1).max(1);
            let mut order = self.recent.clone();
            let mut seen: HashSet<_> = order.iter().copied().collect();
            for w in &layout.windows {
                if w.eligible(&config.hidden_apps) && seen.insert(w.id) {
                    order.push(w.id);
                }
            }
            (order, layout.focused)
        };
        let n = order.len();
        if n == 0 || (n == 1 && Some(order[0]) == layout.focused) {
            return;
        }
        let index = match current.and_then(|id| order.iter().position(|&x| x == id)) {
            Some(i) if reverse => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
            None if reverse => n - 1,
            None => 0,
        };
        self.cycle = Some(Cycle {
            selected: order[index],
            order,
        });
    }

    pub(super) fn preview(&self, layout: &Layout, epoch: u64) -> Option<SwitchPreview> {
        let cycle = self.cycle.as_ref()?;
        let selected = cycle.order.iter().position(|&id| id == cycle.selected)?;
        let labels = cycle
            .order
            .iter()
            .map(|&id| {
                let w = layout.window(id)?;
                let ws = layout.workspace(w.workspace)?;
                let title = if w.title.is_empty() {
                    &w.app_id
                } else {
                    &w.title
                };
                Some(SwitchEntry {
                    app_id: w.app_id.clone(),
                    toplevel: w.foreign_toplevel_identifier.clone(),
                    title: title.split_whitespace().collect::<Vec<_>>().join(" "),
                    location: if layout.outputs.len() == 1 {
                        format!("Workspace {}", ws.name)
                    } else {
                        format!("{}  /  {}", ws.output, ws.name)
                    },
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(SwitchPreview {
            epoch,
            serial: self.serial,
            selected,
            labels,
        })
    }

    pub(super) fn finish(&mut self, serial: u64) -> Option<u64> {
        if self.serial != serial {
            return None;
        }
        Some(self.cycle.take()?.selected)
    }

    pub(super) fn cancel(&mut self) {
        self.cycle = None;
    }
}

#[cfg(test)]
mod tests {
    use super::super::tree::{Window, Workspace};
    use super::*;
    use crate::model::LayoutMode;

    fn fixture() -> (Switcher, Layout, Config) {
        let mut config = Config::default();
        config.sway.layout_mode = LayoutMode::Manual;
        config.hidden_apps.push("skip".into());
        let layout = Layout {
            windows: (1..=5)
                .map(|id| Window {
                    id,
                    workspace: id % 2,
                    foreign_toplevel_identifier: Some(format!("handle-{id}")),
                    app_id: match id {
                        4 => "sway.f1.ghostty",
                        5 => "skip",
                        _ => "same",
                    }
                    .into(),
                    ..Default::default()
                })
                .collect(),
            workspaces: vec![
                Workspace {
                    id: 0,
                    output: "left".into(),
                    ..Default::default()
                },
                Workspace {
                    id: 1,
                    output: "right".into(),
                    ..Default::default()
                },
            ],
            focused: Some(1),
            ..Default::default()
        };
        (Switcher::default(), layout, config)
    }
    #[test]
    fn frozen_across_outputs_forward_reverse_and_once_only_commit() {
        let (mut switcher, mut l, c) = fixture();
        for id in [2, 3, 3, 5, 4, 1] {
            switcher.focused(id);
        }
        switcher.advance(&l, &c, false);
        let preview = switcher.preview(&l, 1).unwrap();
        assert_eq!((preview.selected, preview.labels.len()), (1, 3));
        let selected = &preview.labels[preview.selected];
        assert_eq!(selected.app_id, "same");
        assert_eq!(selected.toplevel.as_deref(), Some("handle-3"));
        assert_eq!(switcher.cycle.as_ref().unwrap().order, [1, 3, 2]);
        l.focused = None;
        l.layer_fallback = Some(2);
        l.windows.push(Window {
            id: 9,
            ..Default::default()
        });
        switcher.advance(&l, &c, false);
        assert_eq!(switcher.cycle.as_ref().unwrap().selected, 2);
        switcher.advance(&l, &c, true);
        assert_eq!(switcher.finish(preview.serial), Some(3));
        assert!(switcher.finish(preview.serial).is_none());
        assert_eq!(switcher.recent, [1, 3, 2]);
    }
    #[test]
    fn closing_selection_cancel_and_old_release_never_retarget() {
        let (mut switcher, mut l, c) = fixture();
        switcher.advance(&l, &c, true);
        let serial = switcher.serial;
        l.windows.retain(|w| w.id != 3);
        switcher.refresh(&l, &c);
        assert!(switcher.finish(serial).is_none());
        switcher.advance(&l, &c, false);
        switcher.cancel();
        switcher.advance(&l, &c, false);
        assert!(switcher.finish(serial).is_none());
        l.windows[1].workspace = 1;
        assert_eq!(switcher.finish(switcher.serial), Some(2));
        switcher.advance(&l, &c, false);
        switcher.refresh(&l, &Config::default());
        assert!(switcher.preview(&l, 1).is_none());
    }
}
