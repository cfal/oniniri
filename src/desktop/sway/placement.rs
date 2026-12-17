//! Only a window::new event can cause placement. A refresh, reconnect,
//! title change or workspace switch must never reorganize existing layouts.
use super::{
    exec, ipc, read_layout,
    tree::{Layout, Window},
};
use crate::model::{Command, Config, LayoutMode};
use anyhow::Result;
use std::{
    collections::{BTreeMap, BTreeSet},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command as Process, task::JoinHandle, time::Instant};

const LAUNCH_WINDOW: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
enum Destination {
    Alone,
    Join {
        anchor: u64,
        workspace: u64,
        below: bool,
    },
}

struct Launch {
    destination: Destination,
    expires: Instant,
    // Dropping the handle detaches the waiter. Never kill a launched app
    // because its placement expired or the compositor disconnected.
    waiter: JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct Placement {
    adopted: BTreeSet<u64>,
    new: BTreeSet<u64>,
    launches: BTreeMap<u32, Launch>,
}

impl Placement {
    pub(super) fn adopt(layout: &Layout) -> Self {
        Self {
            adopted: layout.windows.iter().map(|w| w.id).collect(),
            ..Self::default()
        }
    }

    pub(super) fn mapped(&mut self, id: u64) {
        if !self.adopted.contains(&id) {
            self.new.insert(id);
        }
    }

    pub(super) fn moved(&mut self, id: u64) {
        self.new.remove(&id);
    }

    pub(super) fn pending(&self) -> bool {
        !self.new.is_empty()
    }

    fn prune(&mut self) {
        let now = Instant::now();
        self.launches
            .retain(|_, request| request.expires > now && !request.waiter.is_finished());
    }

    pub(super) fn launch(
        &mut self,
        cmd: &Command,
        layout: &Layout,
        config: &Config,
    ) -> Option<String> {
        if !config.sway.workspace_layouts() {
            return None;
        }
        let destination = match cmd.verb.as_str() {
            "open-alone" => Destination::Alone,
            "open-beside" | "open-below" => {
                let anchor = layout.window(layout.focused?)?;
                if !anchor.visible
                    || anchor.floating
                    || anchor.fullscreen
                    || !anchor.eligible(&config.hidden_apps)
                    || (!cmd.input.is_empty() && cmd.input.parse().ok() != Some(anchor.id))
                {
                    return None;
                }
                Destination::Join {
                    anchor: anchor.id,
                    workspace: anchor.workspace,
                    below: cmd.verb == "open-below",
                }
            }
            _ => return None,
        };
        self.prune();
        let mut process = if let Some(argv) = config.sway.launchers.get(&cmd.target) {
            let mut proc = Process::new(argv.first()?);
            proc.args(&argv[1..]);
            proc
        } else if cmd.target == "terminal" {
            Process::new("kitty")
        } else {
            return Some("Unknown Sway launcher".into());
        };
        let Ok(mut child) = process
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return Some("Could not start the configured Sway launcher".into());
        };
        let pid = child.id()?;
        let waiter = tokio::spawn(async move {
            let _ = child.wait().await;
        });
        self.launches.insert(
            pid,
            Launch {
                destination,
                expires: Instant::now() + LAUNCH_WINDOW,
                waiter,
            },
        );
        None
    }

    pub(super) async fn apply(
        &mut self,
        client: &mut ipc::Client,
        layout: &mut Layout,
        config: &Config,
    ) -> Result<Option<String>> {
        self.prune();
        let mut error = None;
        let pending = std::mem::take(&mut self.new);
        // A single launch mapping several windows cannot identify which one
        // to join. Consume the request without moving any of them.
        let mut ambiguous = BTreeSet::new();
        let mut seen = BTreeSet::new();
        for pid in pending.iter().filter_map(|&id| layout.window(id)?.pid) {
            if self.launches.contains_key(&pid) && !seen.insert(pid) {
                ambiguous.insert(pid);
            }
        }
        for id in pending {
            let Some(w) = layout.window(id) else { continue };
            let explicit = w.pid.and_then(|pid| self.launches.remove(&pid));
            if w.pid.is_some_and(|pid| ambiguous.contains(&pid)) {
                continue;
            }
            let destination = match explicit {
                Some(launch) => launch.destination,
                None if config.sway.layout_mode == LayoutMode::Solo => Destination::Alone,
                None => continue,
            };
            let Some(action) = plan(layout, w, config, destination) else {
                continue;
            };
            let accepted = client.command(&action).await?;
            *layout = read_layout(client).await?;
            if !accepted {
                error = Some("Sway could not complete window placement".into());
            }
        }
        Ok(error)
    }
}

fn plan(layout: &Layout, w: &Window, config: &Config, destination: Destination) -> Option<String> {
    if !config.sway.workspace_layouts()
        || !w.eligible(&config.hidden_apps)
        || w.floating
        || w.fullscreen
        || w.utility
        || w.transient_for.is_some()
        || !layout.on_screen(w)
        || config.sway.native_apps.contains(&w.app_id)
    {
        return None;
    }
    let ws = layout.workspace(w.workspace)?;
    // Respect native assignments to other outputs and reserved workspaces.
    if !layout
        .outputs
        .iter()
        .any(|o| o.focused && o.name == ws.output)
    {
        return None;
    }
    match destination {
        Destination::Alone => {
            if ws
                .name
                .split(':')
                .next()?
                .parse::<u32>()
                .is_ok_and(|n| config.sway.reserved_workspaces.contains(&n))
                || !layout.windows.iter().any(|other| {
                    other.workspace == w.workspace && other.id != w.id && !other.scratchpad
                })
            {
                return None;
            }
            let number = exec::free_workspace(layout, &config.sway.reserved_workspaces)?;
            Some(exec::move_alone(w.id, number, layout.focused == Some(w.id)))
        }
        Destination::Join {
            anchor,
            workspace,
            below,
        } => {
            let a = layout.window(anchor)?;
            if a.workspace != workspace
                || w.workspace != workspace
                || a.id == w.id
                || a.fullscreen
                || a.floating
                || !a.eligible(&config.hidden_apps)
                || !matches!(layout.focused,Some(id) if id==anchor || id==w.id)
            {
                return None;
            }
            Some(exec::split_command(layout, anchor, w.id, below))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::sway::tree::{Output, Workspace};
    fn pair() -> Layout {
        Layout {
            outputs: vec![Output {
                name: "DP".into(),
                current_workspace: Some("1".into()),
                focused: true,
                ..Default::default()
            }],
            workspaces: vec![Workspace {
                id: 10,
                name: "1".into(),
                output: "DP".into(),
                ..Default::default()
            }],
            windows: vec![
                Window {
                    id: 1,
                    workspace: 10,
                    ..Default::default()
                },
                Window {
                    id: 2,
                    workspace: 10,
                    app_id: "edit".into(),
                    ..Default::default()
                },
            ],
            focused: Some(2),
            ..Default::default()
        }
    }
    #[test]
    fn only_new_unmoved_windows_can_be_placed() {
        let mut state = Placement::adopt(&pair());
        state.mapped(2);
        assert!(!state.pending());
        state.mapped(3);
        assert!(state.pending());
        state.moved(3);
        assert!(!state.pending());
    }
    #[test]
    fn preserve_existing_placements_and_only_follow_owned_focus() {
        let mut config = Config::default();
        config.sway.layout_mode = LayoutMode::Solo;
        let mut l = pair();
        let alone = |l: &Layout, c: &Config| plan(l, &l.windows[1], c, Destination::Alone);
        assert_eq!(alone(&l, &config), Some(exec::move_alone(2, 2, true)));
        l.focused = Some(1);
        assert_eq!(alone(&l, &config), Some(exec::move_alone(2, 2, false)));
        for change in [
            (|w: &mut Window| w.scratchpad = true) as fn(&mut Window),
            |w| w.app_id = "sway.f1.ghostty".into(),
            |w| w.floating = true,
            |w| w.fullscreen = true,
            |w| w.transient_for = Some(44),
            |w| w.utility = true,
        ] {
            let mut special = l.clone();
            change(&mut special.windows[1]);
            assert!(alone(&special, &config).is_none());
        }
        config.sway.native_apps.push("edit".into());
        assert!(alone(&l, &config).is_none());
        config.sway.native_apps.clear();
        config.sway.reserved_workspaces.push(1);
        assert!(alone(&l, &config).is_none());
        config.sway.reserved_workspaces.clear();
        l.outputs[0].current_workspace = Some("2".into());
        assert!(alone(&l, &config).is_none());
        let mut l = pair();
        l.windows[0].workspace = 99;
        assert!(alone(&l, &config).is_none());
    }

    #[test]
    fn explicit_joins_require_the_same_live_anchor() {
        let mut l = pair();
        let mut c = Config::default();
        c.sway.layout_mode = LayoutMode::Manual;
        let join = |l: &Layout| {
            plan(
                l,
                &l.windows[1],
                &c,
                Destination::Join {
                    anchor: 1,
                    workspace: 10,
                    below: true,
                },
            )
        };
        assert!(join(&l).unwrap().contains("splitv"));
        l.focused = Some(3);
        assert!(join(&l).is_none());
        l.focused = Some(2);
        l.windows[0].workspace = 12;
        assert!(join(&l).is_none());
    }
}
