//! Pure mapping from UI actions to shell effects.

use crate::model::{Action, Command, Service};
use crate::shell::controller::TriggerKind;
use crate::shell::layout;

#[derive(Clone, PartialEq, Eq)]
pub enum Route {
    Ignore,
    ClosePopup,
    ToggleIdle,
    Send {
        close_window_menu_first: bool,
        command: Command,
    },
    Trigger {
        kind: TriggerKind,
        key: String,
        command: Option<Command>,
    },
}

pub fn route_action(action: Action, window_menu_open: bool) -> Route {
    match action {
        Action::None => Route::Ignore,
        Action::Close => Route::ClosePopup,
        Action::Inhibit => Route::ToggleIdle,
        Action::Send(command) => Route::Send {
            close_window_menu_first: window_menu_open
                && !(command.service == Service::Desktop
                    && matches!(command.verb.as_str(), "width-step" | "height-step")),
            command,
        },
        Action::Panel(key) => Route::Trigger {
            kind: TriggerKind::Panel,
            key,
            command: None,
        },
        Action::Open(key, command) => Route::Trigger {
            kind: TriggerKind::Open,
            key,
            command: Some(command),
        },
    }
}

pub fn command_error_message(verb: &str) -> String {
    format!("Command '{verb}' unavailable (service busy or disconnected); try again")
}

/// A leaf activation inside a tray menu closes the popup after its command is
/// queued once. Tray submenu opens (`menu-open`) keep the popup open.
pub fn closes_tray_menu_after_queue(popup_key: Option<&str>, command: &Command) -> bool {
    popup_key.is_some_and(layout::is_tray_menu) && command.verb == "menu-click"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Action, Command, Service};

    #[test]
    fn simple_actions_route() {
        assert!(matches!(route_action(Action::None, false), Route::Ignore));
        assert!(matches!(
            route_action(Action::Close, false),
            Route::ClosePopup
        ));
        assert!(matches!(
            route_action(Action::Inhibit, false),
            Route::ToggleIdle
        ));
    }

    #[test]
    fn only_desktop_size_steps_keep_the_window_menu_open() {
        for verb in ["width-step", "height-step"] {
            for service in [Service::Desktop, Service::System] {
                let action = Action::Send(Command::new(service, verb, "42"));
                let Route::Send {
                    close_window_menu_first,
                    ..
                } = route_action(action, true)
                else {
                    panic!("expected a resize command")
                };
                assert_eq!(close_window_menu_first, service != Service::Desktop);
            }
        }
    }

    #[test]
    fn send_closes_only_when_window_menu_is_open() {
        let cmd = Command::new(Service::Desktop, "focus", "42");
        let route = route_action(Action::Send(cmd.clone()), true);
        match route {
            Route::Send {
                close_window_menu_first,
                command,
            } => {
                assert!(close_window_menu_first);
                assert_eq!(command.verb, cmd.verb);
                assert_eq!(command.target, cmd.target);
            }
            _ => panic!("expected Send route"),
        }

        let route = route_action(Action::Send(cmd.clone()), false);
        match route {
            Route::Send {
                close_window_menu_first,
                command,
            } => {
                assert!(!close_window_menu_first);
                assert_eq!(command.verb, cmd.verb);
                assert_eq!(command.target, cmd.target);
            }
            _ => panic!("expected Send route"),
        }
    }

    #[test]
    fn panel_and_open_preserve_keys_and_commands() {
        let route = route_action(Action::Panel("main".into()), false);
        match route {
            Route::Trigger { kind, key, command } => {
                assert_eq!(kind, TriggerKind::Panel);
                assert_eq!(key, "main");
                assert!(command.is_none());
            }
            _ => panic!("expected Trigger route"),
        }

        let cmd = Command::new(Service::Tray, "menu", "item-1");
        let route = route_action(Action::Open("tray-item-1".into(), cmd.clone()), false);
        match route {
            Route::Trigger { kind, key, command } => {
                assert_eq!(kind, TriggerKind::Open);
                assert_eq!(key, "tray-item-1");
                let command = command.expect("command preserved");
                assert_eq!(command.verb, cmd.verb);
                assert_eq!(command.target, cmd.target);
            }
            _ => panic!("expected Trigger route"),
        }
    }

    #[test]
    fn tray_menu_leaf_click_closes_after_queue_while_submenus_stay_open() {
        let click = Command::new(Service::Tray, "menu-click", "tray-7").value(42);
        let open = Command::new(Service::Tray, "menu-open", "tray-7").value(42);
        assert!(closes_tray_menu_after_queue(Some("tray-menu-7"), &click));
        assert!(closes_tray_menu_after_queue(Some("tray-menu-7-42"), &click));
        assert!(!closes_tray_menu_after_queue(Some("tray-menu-7"), &open));
        assert!(!closes_tray_menu_after_queue(Some("audio"), &click));
        assert!(!closes_tray_menu_after_queue(None, &click));

        // Right-click DBusMenu opening remains an Open trigger.
        let route = route_action(Action::Open("tray-menu-7".into(), open.clone()), false);
        match route {
            Route::Trigger { kind, key, command } => {
                assert_eq!(kind, TriggerKind::Open);
                assert_eq!(key, "tray-menu-7");
                assert_eq!(command.expect("menu-open command").verb, "menu-open");
            }
            _ => panic!("expected tray menu trigger"),
        }
    }

    #[test]
    fn command_error_message_is_actionable_and_names_only_the_verb() {
        let message = command_error_message("menu");
        assert!(message.contains("menu"));
        assert!(message.contains("unavailable"));
        assert!(message.contains("try again"));
    }
}
