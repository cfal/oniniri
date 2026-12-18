# Oniniri

Oniniri is a Wayland top bar with window buttons, Quick Settings and a system tray for Niri and Sway. By default, each monitor shows the tasks on its active workspace. The bar follows Niri's column order or Sway's container tree. One GPUI application shares device state and the tray across monitors.

## Build and try it

The target environment is Fedora 45 with Niri 26.04 or Sway 1.12, a Wayland session, Vulkan, and a session D-Bus. The repository pins Rust 1.100.0, GPUI 0.3.0 and the Niri IPC crate. Build with Rustup, a C toolchain, pkg-config and the Wayland and xkbcommon development files. Noto Sans, Font Awesome and a desktop icon theme provide the default typography and symbols.

```sh
cargo +1.100.0 build --release --locked
./target/release/oniniri check
./target/release/oniniri --no-tray
```

Run the last command from a terminal inside the compositor you want to use. **The preview adds a second bar** if Waybar or swaybar is running. It reserves space until you exit it. The flag keeps the existing tray owner in charge, even across configuration reloads. Device controls still operate real devices. The build and preview leave your login startup, keyboard bindings and desktop configuration files alone.

From a second terminal in this checkout, try the calendar and then close the preview.

```sh
./target/release/oniniri ctl panel calendar
./target/release/oniniri ctl quit
```

### Trial with application icons

Run without `--no-tray` for a replacement session. The tray needs the `org.kde.StatusNotifierWatcher` name on the session bus. If another watcher owns it, Oniniri reports a conflict and leaves the owner running.

If your Niri config includes `spawn-at-startup "waybar"`, leave it in place for the trial. For a temporary handoff, quit the preview, stop the existing Waybar process, verify that the watcher name is free, then run `./target/release/oniniri` in the foreground. Check the network menu, Bluetooth and the tray icons of your running apps. To roll back, quit Oniniri and run `niri msg action spawn -- waybar`. Check the tray again. With the original startup entry intact, a fresh Niri login starts Waybar. Leave autostart alone until real applets, idle lock, suspend, hotplug and power use have been checked.

### Start on Sway

To use Oniniri as your only bar, install the release binary where your Sway session can find it.

```sh
install -Dm755 target/release/oniniri ~/.local/bin/oniniri
```

In `~/.config/sway/config`, replace the stock `bar { ... }` block with this line and start a fresh session.

```sway
exec ~/.local/bin/oniniri
```

Oniniri reads `SWAYSOCK` from Sway and `NIRI_SOCKET` from Niri. If both are set in a nested session, it checks the Wayland display in Niri's socket name and falls back to the desktop name for custom socket paths. If detection is ambiguous, unset the outer session's socket variable before starting the bar.

With the default Sway settings, click a task to focus it, middle-click to close it and right-click to open its menu. Use the split button on a different tiled task to place it beside the focused window, or right-click the button to place it below. Sway controls the final sizes and redistributes space when a window closes. Clicking a focused tile cycles through half width, one third and fullscreen when the layout permits. Fullscreen covers the bar. Use Sway's default Super+F to leave fullscreen or run `oniniri ctl cycle-width` to return to half width. The workspace chooser switches to the selected workspace's last active window. The Power panel uses the current monitor's available modes. Confirmed logout runs `swaymsg exit`.

### Optional Sway workspace layouts

Set `layout_mode` in `~/.config/oniniri/config.toml` to keep window buttons across workspace changes. The setting only affects Sway.

```toml
[sway]
layout_mode = "solo"
```

| Mode | Window buttons on each monitor | New tiled windows |
| --- | --- | --- |
| `native` (default) | Current workspace | Sway places them |
| `manual` | All workspaces on this monitor | Sway places them unless you request a layout |
| `solo` | All workspaces on this monitor | Open alone below the bar, using an empty current workspace or a free number |

In `manual` and `solo`, selecting a window recalls its current workspace and focuses the window. Repeat clicks leave sizes alone. Windows on screen have a blue-gray background. Matching numbers identify tiles in the same layout. Starting Oniniri adopts your open windows in place.

- To add a window from another workspace on the same monitor, focus the destination tile. Click the other window's split button to put it on the right, or right-click that button to put it below.
- To take a tile out of a layout, right-click its window button and choose **Separate**. Its neighbors reclaim the space.
- To open a new terminal, right-click the focused tile's button and choose **Open alone**, **Open beside** or **Open below**. The corresponding commands are `oniniri ctl open alone`, `oniniri ctl open beside` and `oniniri ctl open below`.

For keyboard switching, install the sample bindings from the repository, add `include ~/.config/sway/oniniri-bindings.conf` once to your Sway config and run `swaymsg reload`. Remove conflicting shortcuts before reloading. Omit the include if you use a separate switcher or return to `native`.

```sh
install -Dm644 examples/sway-bindings.conf ~/.config/sway/oniniri-bindings.conf
```

Hold Alt and press Tab to browse recent windows from left to right across all monitors. The switcher takes a snapshot of each visible card on demand. If Sway cannot provide a window image, the card shows its app icon and title. Shift+Tab goes back. Release Alt to select, or press Escape to cancel. Super+Shift+Enter opens a terminal beside the focused tile and Super+Ctrl+Enter opens one below it.

For apps with Sway placement rules, put exact app IDs in `sway.native_apps` and assigned workspace numbers in `sway.reserved_workspaces`. Automatic placement skips floating windows, scratchpads and hidden apps. The default terminal is Kitty. Define named argument lists under `[sway.launchers]` to override `terminal` or use a command such as `oniniri ctl open below editor`. A join requires a window owned by the launched process within ten seconds. Apps that reuse another process may need the split button instead.

### Window groups

Buttons with the same small number belong to the same group. In native mode, Sway reports tabbed and stacked groups. Niri reports columns containing multiple windows. Numbering starts at 1 in button order on each workspace. In the default mode a group needs at least two visible buttons to get a number. In workspace modes a filtered sibling still counts toward a shared layout. The yellow edge marks the focused window.

### Using the Niri strip

| Gesture | Result |
| --- | --- |
| Click a window | Focus it. Clicking the focused task cycles maximized, half, third, then maximized. |
| Hover another tiled window and click its **◫** | Divide the focused window's current width in half. The chosen window goes on the right, even if it started on the left. |
| Right-click **◫** | Keep the focused column's width and divide its available height equally. The chosen window goes below the focused one. Use Detach in the window menu to separate them. |
| Drag to the left or right third of a button | Move the column before or after the destination, including its stacked siblings. |
| Drag to the middle third | Stack at the destination. Use the window menu to detach a member. |
| Double-click, middle-click, right-click | Maximize or restore, request close, or open a compact menu of available window actions. Close is at the bottom. |
| Wheel over overflowing tasks | Scroll without changing focus. Hover a truncated title for the full text. |

The **◫** control covers the last 24 logical pixels of the button. Both clicks require two single-window tiled columns on the same workspace. Moving a column can briefly change focus. If you split A and B side by side, then stack C below B, Oniniri uses the last split to keep A visible on the left and return focus to B. This requires A and B to retain their original split widths and order. Niri applies its normal gaps and application size constraints.

Shift+click anywhere on the button, the window menu's split action and `ctl split` give each window half the screen and preserve their relative order. Niri can withhold keyboard modifiers from an unfocused layer.

Right-click a tiled window's button to adjust **Width** for the whole column or **Height** for that window's row. The **−** and **+** buttons change the size in 5 percentage point steps and leave the menu open. You can also select a row with ↑ or ↓ and adjust it with ← or →. The percentages reflect Niri's reported tile size relative to the monitor, excluding the bar. Gaps, other reserved space and application limits can affect the result.

Floating windows sit at the end of the list and stay out of column calculations. The dedicated F1 Ghostty and Xwayland Video Bridge are hidden.

If F1 opens before any other window, the first workspace can end up named `terminal`. Normal apps there still get buttons. When Ghostty has focus, the bar keeps the usual workspace's buttons in view if it has any. Use the workspace chooser to reach apps sharing Ghostty's workspace.

Undo appears on the affected window buttons' menus while the most recent supported layout change still matches. A multi-step operation can stop partway through if another application closes or focus moves. Niri does not provide atomic layout transactions. Check the current arrangement before retrying.

## Controls

Click a module again or press Escape to dismiss its panel. Right-click Bluetooth for Quick Settings. A green radio indicator means enabled, gray means off, and a question mark means the state is unknown. The connection itself is shown separately.

| Module | Controls |
| --- | --- |
| Tray | Keep `nm-applet` running and the tray enabled for its network list, VPNs, radio toggles and connection editor. Oniniri hides the duplicate icon while Network can open that menu. |
| Sound | Drag the output and microphone sliders to adjust volume as you move. Choose an **Output limit** of 100% (default), 150% or 200%. Scroll to adjust output, right-click to mute or unmute output, middle-click for GNOME Sound Settings. |
| Bluetooth | Show connected, paired and other known devices. Choose **Open Blueman** to manage or pair devices. Oniniri hides the duplicate Blueman tray icon and leaves the applet running. |
| Network | Click for Wi-Fi, mobile data and VPNs in one panel. Right-click opens the NetworkManager applet menu when available and the Network panel otherwise. If the applet temporarily removes a submenu during a scan, choose **Open Network** or wait for the list to return. |
| Brightness | Click the sun and drag the slider to adjust the screen as you move. Use − and + for 20-point steps or scroll for smaller steps. Reads on resume never set a level. |
| Power | Shows battery percentage, the profile icon and a green dot while charging. Click for power profiles, the idle inhibitor, the current monitor’s supported refresh rates, session actions and per-core CPU meters. The meters show “Loading…” in place while the first readings arrive. Right-click cycles profiles. Middle-click toggles remaining time. |
| Clock, throughput | The clock shows times like 6:14 PM. Click for a calendar or right-click for the date. The fixed-width speed display shows download above upload. Hover for individual interface rates. |

The **Idle inhibitor** in Power stays on after you close the popup. Turn it off in Power to resume normal idle behavior. Keep swayidle and its before-sleep lock hook running.

Raising the output limit unlocks more slider and scroll range without turning up the volume. Lowering the limit also turns down an output above that limit. A marker shows 100% on the slider. The amber range above it can distort sound. Each connected output has its own limit until the audio service restarts or the device disappears. The microphone stays capped at 100%. Compositor volume shortcuts that call an external mixer keep their own limits.

Audio uses `pactl` against PipeWire's PulseAudio interface. Networking uses NetworkManager, ModemManager and BlueZ. Power controls use UPower, power profiles and logind. Some actions require your existing authorization agent. For GNOME Sound Settings the bar can use the existing `~/.config/waybar/open-sound-settings.sh` helper. Without it, the bar launches GNOME Settings directly.

## Configuration and commands

Without a configuration file the bar uses its defaults. [Example configuration](examples/config.toml) shows the module order, colors and laptop interface list. Change the interfaces to match `ip link` on another computer. Oniniri watches `$XDG_CONFIG_HOME/oniniri/config.toml`, normally `~/.config/oniniri/config.toml`. A bad edit shows a diagnostic and keeps the last working configuration. Run `oniniri check` to validate a file without starting the UI.

The panel and quit commands work on both compositors. These examples use Niri window IDs and include Niri-specific actions such as Undo, Overview and the dedicated scratchpad. An accepted command is queued for the running session. Its result is reflected in the desktop or the panel. The control socket lives under the user runtime directory and accepts a fixed set of operations.

```sh
./target/release/oniniri ctl split next
./target/release/oniniri ctl split previous
./target/release/oniniri ctl split 42     # use a window ID from niri msg windows
./target/release/oniniri ctl undo
./target/release/oniniri ctl cycle-width
./target/release/oniniri ctl overview
./target/release/oniniri ctl scratchpad
./target/release/oniniri ctl panel main
```

The former `cpu` shortcut now opens Power. Older configurations with separate `idle`, `cpu`, `battery`, `profile` or `refresh_rate` modules load as one `power` module. Oniniri leaves the file untouched.

Other panel names are `audio`, `network`, `bluetooth`, `brightness`, `power` and `calendar`. Both `wifi` and `mobile` still open the combined Network panel. Existing F1–F5 shortcuts work independently of the bar.

## Tests and limits

```sh
cargo +1.100.0 fmt --all -- --check
cargo +1.100.0 test --locked
cargo +1.100.0 clippy --locked --all-targets -- -D warnings
cargo +1.100.0 build --locked
tests/nested.sh target/debug/oniniri
tests/sway.sh target/debug/oniniri
tests/sway.sh target/debug/oniniri --layouts
```

The Sway test starts a headless compositor with a private home directory and bus. It uses Kitty, swaymsg, dbus-run-session, jq, wtype, grim and Python 3 to verify the bar reservation, focus, menu, splits, close, workspace switching, resizing and output hotplug. The `--layouts` run checks solo placement, split and separate actions, nested layout recall and Alt+Tab across two virtual monitors.

The nested Niri test needs Sway, Niri, dbus-run-session, busctl, Alacritty, jq, wlrctl, wtype, grim, Python 3 and a working Vulkan driver. It uses a private home directory, a separate session bus and headless Wayland sockets. It checks a 2880 × 1800 output at 160%, window actions, visible panel content, dismissal, idle inhibition, configuration changes and tray ownership. Set `KEEP_LOGS=1` to keep its temporary directory for inspection.

GPUI passes file drags to the bar but filters out link-only drags on Wayland. The strip currently handles one drag on one output at a time. The [design](DESIGN.md) describes later work on group selection, cross-monitor drags, timed display-profile rollback and additional scratchpads. The nested test cannot establish physical battery life, refresh-rate behavior, mobile coverage or actual suspend and lock behavior.
