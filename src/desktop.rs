//! Compositor boundary. Select one backend before starting the runtime.
//!
//! A backend owns its connection, event stream, reconnect handling and layout
//! policy. It publishes ordered tasks, optional gestures, workspace controls,
//! output modes and menu actions through the same model as the other services.
//! Window and workspace IDs are opaque to the shell. The backend must validate
//! each targeted command against the current connection epoch and live state.

mod niri;
mod rates;
mod sway;

use crate::model::Context;
use futures::future::BoxFuture;
use std::{env, path::Path};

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
    /// Resizing a keyboard-interactive layer revokes its focus on this compositor.
    pub fixed_popup_layer: bool,
}

/// Probe without connecting. The runtime claims the application socket before
/// it starts the selected worker, so a second instance has no side effects.
pub fn detect() -> anyhow::Result<Backend> {
    let niri = env::var_os("NIRI_SOCKET");
    let sway = env::var_os("SWAYSOCK");
    select(
        niri.as_deref().map(Path::new),
        sway.as_deref().map(Path::new),
        &env::var("WAYLAND_DISPLAY").unwrap_or_default(),
        &env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
    )
}

fn select(
    niri: Option<&Path>,
    sway: Option<&Path>,
    display: &str,
    desktop: &str,
) -> anyhow::Result<Backend> {
    let niri = niri.filter(|p| !p.as_os_str().is_empty());
    let sway = sway.filter(|p| !p.as_os_str().is_empty());
    match (niri, sway) {
        (Some(_), None) => Ok(niri::BACKEND),
        (None, Some(_)) => Ok(sway::BACKEND),
        (None, None) => anyhow::bail!("Start Oniniri from a Niri or Sway session"),
        (Some(path), Some(_)) => {
            // Nested compositors inherit the outer session's environment.
            // Niri's usual socket name identifies its Wayland display.
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if let Some((wayland, pid)) = name
                .strip_prefix("niri.")
                .and_then(|s| s.strip_suffix(".sock"))
                .and_then(|s| s.rsplit_once('.'))
                && pid.parse::<u32>().is_ok()
                && !display.is_empty()
            {
                return Ok(
                    if Path::new(display).file_name() == Some(wayland.as_ref()) {
                        niri::BACKEND
                    } else {
                        sway::BACKEND
                    },
                );
            }
            for part in desktop.split(':') {
                if part.eq_ignore_ascii_case("sway") {
                    return Ok(sway::BACKEND);
                }
                if part.eq_ignore_ascii_case("niri") {
                    return Ok(niri::BACKEND);
                }
            }
            anyhow::bail!(
                "Both NIRI_SOCKET and SWAYSOCK are set. Unset the one outside this session."
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_only_the_current_compositor() {
        let n = Some(Path::new("/tmp/niri.wayland-2.123.sock"));
        let s = Some(Path::new("/tmp/sway-ipc.1000.99.sock"));
        assert!(select(None, None, "wayland-1", "sway").is_err());
        assert!(select(Some(Path::new("")), None, "wayland-1", "").is_err());
        assert_eq!(
            select(n, None, "wayland-2", "").unwrap().logout,
            niri::BACKEND.logout
        );
        assert_eq!(
            select(None, s, "wayland-1", "").unwrap().logout,
            sway::BACKEND.logout
        );
        assert_eq!(
            select(n, s, "wayland-2", "sway").unwrap().logout,
            niri::BACKEND.logout
        );
        assert_eq!(
            select(n, s, "wayland-3", "niri").unwrap().logout,
            sway::BACKEND.logout
        );
        let custom = Some(Path::new("/tmp/custom.sock"));
        assert_eq!(
            select(custom, s, "", "sway:wlroots").unwrap().logout,
            sway::BACKEND.logout
        );
        assert!(select(custom, s, "", "").is_err());
    }
}
