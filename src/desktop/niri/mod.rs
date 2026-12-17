//! Desktop service: Niri events, per-output task snapshots, display controls
//! and window layout commands.

mod exec;
mod ipc;
mod plan;
mod state;
mod view;

use super::{Backend, LogoutCommand};
use crate::model::{Context, Service};
use ipc::{SocketSource, StreamMsg, event_stream_loop};
use state::NiriState;
use tokio::sync::mpsc;

const EVENT_QUEUE: usize = 256;

const BACKEND: Backend = Backend {
    run: |ctx| Box::pin(run_with_source(ctx, SocketSource::Env)),
    logout: LogoutCommand {
        program: "niri",
        args: &["msg", "action", "quit", "--skip-confirmation"],
    },
};

pub(super) fn detect() -> Option<Backend> {
    SocketSource::Env
        .path()
        .filter(|path| !path.as_os_str().is_empty())
        .map(|_| BACKEND)
}

async fn run_with_source(mut ctx: Context, source: SocketSource) {
    let mut settings = ctx.settings.clone();
    let mut settings_open = true;
    let mut current_settings = {
        let _ = settings.borrow_and_update();
        settings.borrow().clone()
    };

    let mut state = NiriState {
        bar_height: current_settings.config.bar.height,
        ..Default::default()
    };
    let (event_tx, mut event_rx) = mpsc::channel::<StreamMsg>(EVENT_QUEUE);
    let event_source = source.clone();
    let event_task = tokio::spawn(event_stream_loop(move || event_source.path(), event_tx));
    let mut event_open = true;
    let mut was_ready = false;

    let hidden = current_settings.config.hidden_apps.clone();
    ctx.publish(view::build_view_for_panel(
        &state,
        &hidden,
        current_settings.panel.as_deref(),
    ));

    loop {
        tokio::select! {
            biased;
            message = event_rx.recv(), if event_open => {
                let mut force_refresh = false;
                let mut check_outputs = false;
                let mut pending = Some(message);
                loop {
                    let next = match pending.take() {
                        Some(message) => Some(message),
                        None => match event_rx.try_recv() {
                            Ok(message) => Some(Some(message)),
                            Err(_) => None,
                        },
                    };
                    let Some(message) = next else { break; };
                    match message {
                        Some(StreamMsg::Connected { identity }) => {
                            state.on_connected(identity);
                            force_refresh = true;
                            was_ready = false;
                        }
                        Some(StreamMsg::Event(event)) => {
                            let workspaces_changed =
                                matches!(&event, niri_ipc::Event::WorkspacesChanged { .. });
                            state.apply_event(event);
                            if workspaces_changed {
                                check_outputs = true;
                            }
                        }
                        Some(StreamMsg::Disconnected { connected }) => {
                            state.reset_on_disconnect(if connected {
                                "Niri IPC connection lost"
                            } else {
                                "Niri IPC unavailable"
                            });
                            was_ready = false;
                            while ctx.commands.try_recv().is_ok() {}
                        }
                        None => {
                            event_open = false;
                            state.reset_on_disconnect("Niri IPC unavailable");
                            was_ready = false;
                            while ctx.commands.try_recv().is_ok() {}
                            break;
                        }
                    }
                }
                if state.connected
                    && (force_refresh || (check_outputs && needs_output_refresh(&state)))
                    && let Some(path) = source.path()
                {
                    let client = ipc::Client::new(&path, state.socket_identity);
                    let _ = exec::refresh_outputs(&client, &mut state).await;
                }
                if !was_ready && state.ready() && state.connected {
                    // Commands queued before fresh snapshots matched this epoch
                    // belong to the previous stream and must not execute.
                    while ctx.commands.try_recv().is_ok() {}
                }
                was_ready = state.ready() && state.connected;
                let hidden = current_settings.config.hidden_apps.clone();
                ctx.publish(view::build_view_for_panel(
                    &state,
                    &hidden,
                    current_settings.panel.as_deref(),
                ));
            }
            command = ctx.commands.recv() => {
                let Some(command) = command else { break; };
                let acceptable = state.connected
                    && state.ready()
                    && (command.epoch == 0 || command.epoch == state.epoch);
                if acceptable && command.service == Service::Desktop {
                    if let Some(path) = source.path() {
                        exec::handle_command(&path, &mut state, command).await;
                    }
                    let hidden = current_settings.config.hidden_apps.clone();
                    ctx.publish(view::build_view_for_panel(
                        &state,
                        &hidden,
                        current_settings.panel.as_deref(),
                    ));
                }
            }
            changed = settings.changed(), if settings_open => {
                match changed {
                    Ok(()) => {
                        let new_settings = settings.borrow_and_update().clone();
                        if current_settings.panel_epoch != new_settings.panel_epoch {
                            state.resize_steps = [None, None];
                        }
                        current_settings = new_settings;
                        state.bar_height = current_settings.config.bar.height;
                        let hidden = current_settings.config.hidden_apps.clone();
                        ctx.publish(view::build_view_for_panel(
                            &state,
                            &hidden,
                            current_settings.panel.as_deref(),
                        ));
                    }
                    Err(_) => settings_open = false,
                }
            }
        }
    }

    event_task.abort();
}

fn needs_output_refresh(state: &NiriState) -> bool {
    let workspace_outputs: Vec<&str> = state
        .workspaces
        .values()
        .filter_map(|workspace| workspace.output.as_deref())
        .collect();
    if workspace_outputs.is_empty() {
        return false;
    }
    if state.outputs.is_empty() {
        return true;
    }
    workspace_outputs
        .iter()
        .any(|name| !state.outputs.contains_key(*name))
}

#[cfg(test)]
mod tests;
