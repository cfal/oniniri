//! One Sway connection generation spans both the subscription and request
//! sockets. Rebuild the tree after an event burst rather than trying to infer
//! split and workspace ancestry from the individual window events.

mod exec;
mod ipc;
mod placement;
mod switcher;
mod tree;
mod view;

use super::{Backend, LogoutCommand};
use crate::model::{Context, Service, View};
use anyhow::{Result, bail};
use ipc::Change;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::{self, Instant};
use tree::Layout;

pub(super) const BACKEND: Backend = Backend {
    fixed_popup_layer: true,
    run: |ctx| Box::pin(run(ctx)),
    logout: LogoutCommand {
        program: "swaymsg",
        args: &["exit"],
    },
};

async fn run(ctx: Context) {
    let Some(path) = std::env::var_os("SWAYSOCK") else {
        return;
    };
    run_at(ctx, PathBuf::from(path)).await
}

const RETRY: Duration = Duration::from_millis(200);
const BATCH: Duration = Duration::from_millis(16);

async fn run_at(mut ctx: Context, path: PathBuf) {
    let mut delay = RETRY;
    let mut epoch = 0u64;
    loop {
        epoch = epoch.wrapping_add(1).max(1);
        let started = Instant::now();
        if session(&mut ctx, &path, epoch).await.is_ok() {
            return;
        }
        ctx.publish(View {
            error: Some("Sway IPC unavailable".into()),
            ..View::default()
        });
        let retry = Instant::now() + delay;
        loop {
            tokio::select! {
                biased;
                _ = time::sleep_until(retry) => break,
                cmd = ctx.commands.recv() => if cmd.is_none() {return;},
            }
        }
        delay = if started.elapsed() >= Duration::from_secs(10) {
            RETRY
        } else {
            (delay * 2).min(Duration::from_secs(10))
        };
    }
}

async fn read_layout(client: &mut ipc::Client) -> Result<Layout> {
    Layout::parse(client.tree().await?, client.outputs().await?)
}

// Resolve at commit time. The window may have moved to a different live
// layout while the pointer was down or the switcher was open.
async fn select_window(
    client: &mut ipc::Client,
    layout: &mut Layout,
    id: u64,
    hidden: &[String],
) -> Result<Option<String>> {
    let Some(target) = layout.selection(id, hidden) else {
        return Ok(None);
    };
    if layout.focused == Some(target) {
        return Ok(None);
    }
    let accepted = client.command(&format!("[con_id={target}] focus")).await?;
    *layout = read_layout(client).await?;
    Ok((!accepted || layout.focused != Some(target))
        .then(|| "Sway did not focus the selected window".into()))
}

async fn session(ctx: &mut Context, path: &Path, epoch: u64) -> Result<()> {
    let (mut client, mut events) = ipc::connect(path).await?;
    let mut layout = read_layout(&mut client).await?;
    // Even untagged CLI actions queued before readiness belong to the old
    // desktop. Never replay one against a new set of container IDs.
    while ctx.commands.try_recv().is_ok() {}
    let mut placement = placement::Placement::adopt(&layout);
    let mut switcher = switcher::Switcher::default();
    let mut revision = 1u64;
    let mut settings_open = true;
    let mut refresh = None;
    let mut error = None;
    loop {
        let settings = ctx.settings.borrow_and_update().clone();
        if placement.pending() && refresh.is_none() {
            error = placement
                .apply(&mut client, &mut layout, &settings.config)
                .await?
                .or(error);
        }
        switcher.refresh(&layout, &settings.config);
        let mut view = view::build(&layout, &settings, epoch, revision);
        view.switcher = switcher.preview(&layout, epoch);
        view.error = error.take();
        ctx.publish(view);
        loop {
            let deadline = refresh.unwrap_or_else(Instant::now);
            tokio::select! {
                _ = time::sleep_until(deadline), if refresh.is_some() => {
                    layout = read_layout(&mut client).await?;
                    refresh = None;
                    break;
                }
                event = events.next() => {
                    match event? {
                        Change::Shutdown => bail!("Sway shut down"),
                        Change::Focus => revision = revision.wrapping_add(1),
                        Change::Focused(id) => {
                            revision = revision.wrapping_add(1);
                            if settings.config.sway.workspace_layouts() {
                                switcher.focused(id);
                            }
                        }
                        Change::Switch { reverse } => {
                            if settings.config.sway.workspace_layouts() {
                                layout = read_layout(&mut client).await?;
                                refresh = None;
                                switcher.advance(&layout, &settings.config, reverse);
                                break;
                            }
                        }
                        Change::CancelSwitch => {
                            switcher.cancel();
                            break;
                        }
                        Change::New(id) if settings.config.sway.workspace_layouts() => placement.mapped(id),
                        Change::Moved(id) => placement.moved(id),
                        Change::New(_) | Change::Layout | Change::Output => {}
                    }
                    refresh.get_or_insert_with(|| Instant::now() + BATCH);
                }
                command = ctx.commands.recv() => {
                    let Some(cmd) = command else {return Ok(())};
                    if cmd.service != Service::Desktop || (cmd.epoch != 0 && cmd.epoch != epoch) {
                        continue;
                    }
                    layout = read_layout(&mut client).await?;
                    refresh = None;
                    let config = ctx.settings.borrow().config.clone();
                    if matches!(cmd.verb.as_str(), "switch-commit" | "switch-cancel") {
                        if let Ok(serial) = cmd.target.parse()
                            && let Some(id) = switcher.finish(serial)
                            && cmd.verb == "switch-commit" && config.sway.workspace_layouts()
                        {
                            error = select_window(&mut client, &mut layout, id, &config.hidden_apps).await?;
                        }
                    } else if cmd.verb.starts_with("open-") {
                        error = placement.launch(&cmd, &layout, &config);
                    } else if config.sway.workspace_layouts() && cmd.verb == "focus" {
                        if let Ok(id) = cmd.target.parse() {
                            error = select_window(&mut client, &mut layout, id, &config.hidden_apps).await?;
                        }
                    } else if !matches!(cmd.verb.as_str(), "outputs" | "resume")
                        && let Some(action) = exec::plan_configured(&layout, &cmd, &config)
                    {
                        if !client.command(&action).await? {
                            error = Some("Sway declined the window or display change".to_string());
                        }
                        // Sway does not signal every resize. Read back the
                        // actual dimensions even when the command succeeded.
                        layout = read_layout(&mut client).await?;
                    }
                    break;
                }
                result = ctx.settings.changed(), if settings_open => {
                    if result.is_err() {
                        settings_open = false;
                        continue;
                    }
                    // An external resize can be silent too.
                    let changed = ctx.settings.borrow().panel.as_deref()
                        .is_some_and(|key| key == "power" || key.starts_with("window-"));
                    if changed {
                        layout = read_layout(&mut client).await?;
                        refresh = None;
                    }
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
