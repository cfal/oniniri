//! Compositor boundary. Select one backend before starting the runtime.
//!
//! A backend owns its connection, event stream, reconnect handling and layout
//! policy. It publishes ordered tasks, optional gestures, workspace controls,
//! output modes and menu actions through the same model as the other services.
//! Window and workspace IDs are opaque to the shell. The backend must validate
//! each targeted command against the current connection epoch and live state.

mod niri;

use crate::model::Context;
use futures::future::BoxFuture;

/// Passed to the system service for its confirmed logout action only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogoutCommand {
    pub program: &'static str,
    pub args: &'static [&'static str],
}

/// One worker owns all displays and serves both CLI and UI requests.
/// The future runs until the command channel closes.
#[derive(Clone, Copy)]
pub struct Backend {
    pub run: fn(Context) -> BoxFuture<'static, ()>,
    pub logout: LogoutCommand,
}

/// Probe without connecting. The runtime claims the application socket before
/// it starts the selected worker, so a second instance has no side effects.
pub fn detect() -> anyhow::Result<Backend> {
    niri::detect().ok_or_else(|| anyhow::anyhow!("Start Oniniri from a Niri session"))
}
