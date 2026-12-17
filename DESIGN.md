# Oniniri

**Design proposal · 17 December 2026 · Fedora 45 / Niri 26.04 / Sway 1.12**

[Reference review](#what-to-take-from-niri-bar) · [Window interactions](#window-interactions) · [Panels](#panels-and-controls) · [Implementation](#implementation) · [Rollout](#delivery-and-acceptance)

Oniniri is a taskbar and set of quick settings panels for Niri and Sway written in Rust with GPUI. The original interaction proposal below describes Niri. Its main job is to let you arrange windows directly from the bar. The first release should be able to replace the current Waybar session without giving up its window controls, tray, cellular support or battery life.

**The first interaction to build is Shift+click to split any two windows.** Suppose the strip reads `Editor | Files | Browser | Terminal` and Editor has focus. Shift+click Browser. Editor and Browser now occupy the left and right halves of the screen, Files moves after them, and typing still goes to Editor. A later “Undo split” can put Browser back. No trip through Overview, no counting columns.

## Scope and decisions

- One application owns the bar, popups, tray host and hardware state. Each monitor gets a view of that state. The compositor owns layout and focus. Existing services such as NetworkManager remain authoritative for their devices.
- Start with the existing horizontal top bar. Support multiple outputs and fractional scaling from the first prototype. Keep Fuzzel, Mako, swaylock, swayidle, polkit, nm-applet and Blueman. No dock, notification server, clipboard history, or plugin ABI.
- Use GPUI for the new UI. Prove placement, input, rendering cost and idle inhibition before committing to a full port. Pin matching GPUI packages to one tested revision and commit the lockfile. [GPUI versioning](https://gpui.rs/docs/reference/versioning/)
- Write the implementation in Oniniri. Use the reference projects for behavior and test cases. Review provenance before importing source. No Oniniri license has been chosen.

## What to take from niri-bar

Reviewed [nNoidea/niri-bar 0.6.2 at 6847b1b](https://github.com/nNoidea/niri-bar/tree/6847b1b21834d22b8c5e8738549c98db291aff31). Its Rust implementation uses GTK4 and Cairo. The most useful parts are independent of the renderer.

| Observation in the source | Oniniri decision |
| --- | --- |
| [The taskbar tracks manual scrolling and focus separately](https://github.com/nNoidea/niri-bar/blob/6847b1b21834d22b8c5e8738549c98db291aff31/src/niri/viewport.rs#L95-L184). | Let the user scroll away from the active button. A clock tick, changed window title or tray update must never pull the strip back. Reveal a newly focused button with one neighbor of context where possible. |
| [Drag decisions count distinct columns on the destination workspace](https://github.com/nNoidea/niri-bar/blob/6847b1b21834d22b8c5e8738549c98db291aff31/src/niri/drag/state.rs#L312-L483). | Keep window ID, button position and Niri column index separate. Compute a drop from the current layout on release. Preview locally during motion. |
| [Monitor updates coalesce into one pass with a possible follow-up](https://github.com/nNoidea/niri-bar/blob/6847b1b21834d22b8c5e8738549c98db291aff31/src/monitor.rs#L19-L48). | Reconcile surfaces by output identity after hotplug, scale changes and wake. A temporarily unmatched monitor gets no window titles from other outputs. |
| [Modules survive unrelated changes](https://github.com/nNoidea/niri-bar/blob/6847b1b21834d22b8c5e8738549c98db291aff31/src/modules/mod.rs#L283-L324). | Changing a color or rearranging the bar must leave the tray watcher, audio session and Niri stream connected. Show invalid settings in a small, actionable error badge. |
| [One tray service tracks owners separately from menu clients](https://github.com/nNoidea/niri-bar/tree/6847b1b21834d22b8c5e8738549c98db291aff31/src/modules/tray). | Share one host across outputs, bind menu state to the live owner, and discard delayed replies from apps that have exited. |
| [The runtime separates UI, async I/O and bounded blocking work](https://github.com/nNoidea/niri-bar/blob/6847b1b21834d22b8c5e8738549c98db291aff31/ARCHITECTURE.md). | Keep layout decisions testable without a display. Move icon decoding and file reads off the UI thread. Measure the worker count with GPUI before tuning it. |

Keep our titled, equal-width buttons and module-specific panels. Skip executable and Electron archive scanning for icons. Resolve explicit overrides, desktop entries and theme icons, then use a stable fallback. Cache by name, size, scale and theme with byte and entry limits.

## The bar at a glance

```text
[ Editor ][ Browser ][ Files ][ Terminal ]  tray · sound · BT · signal · sun · power · clock · speed
<──────────── flexible width ────────────>  <──────────────────── measured right-hand modules ────────────────────────────────>
```

Use 30 logical pixels of reserved height, top edge, bottom layer, no keyboard focus. Fullscreen may cover the bar. Test the laptop's 2880 × 1800 panel at 160% (1800 × 1125 logical). Use Noto Sans at 14 px, 16 px window icons, 7 px horizontal padding and zero gaps. Keep the first button flush with the edge, including its background. The active button has a `#171b22` background, white text and a 2 px yellow top edge. Paint the edge over the background so icons and titles stay aligned. Start from the current dark module colors and black clock.

Measure the right side first. Split the remainder evenly among window buttons, distributing rounding error across boundaries. Truncate titles and reveal the full title on hover. Below 80 px per button, reserve scroll controls and show a scrollable slice. Keep the hit targets and the painted bounds identical. With extremely little space, collapse low-priority status modules into an overflow menu before hiding the active task or clock.

### Window interactions

| Gesture | Result |
| --- | --- |
| Click a different window | Focus it by Niri ID. |
| Click the focused window or press Super+R | Cycle maximized → half → third → maximized. The final step uses Niri's maximize-to-edges action, like F2. |
| Double-click / middle-click / right-click | Maximize or restore / request close / show a window menu with width, split, float, center, tab, move and close actions. |
| Shift+click | Split the focused window and the chosen window 50/50. Preserve their relative left-to-right order. |
| Click **◫** on a partner | Divide the focused tile's current width equally and place the partner on its right. Keep the original focus. |
| Right-click **◫** | Stack the partner below the focused tile in its column. Use normal column display and equal heights. |
| Drag between buttons | Preview an insertion marker. Drop to move the column, preserving stacked siblings. Offer an explicit detach action to move one member instead. |
| Wheel over an overflowing task strip | Scroll buttons without changing focus. No accidental resizing. |
| Drag a file or link over a button | After 500 ms, focus the target so the application can take the drop. The bar never opens the payload. |

Focus an unfocused target on click without waiting for the double-click timeout. Defer the width cycle on an already focused target until a double-click is ruled out. A drag cancels the click. Capture the original focus before opening a menu. Read modifiers from the pointer event without accessing raw keyboard devices.

Keep the width thresholds from `cycle-width.py` for manually resized columns. Divide tile width by the logical width of its own output. At 75% or more, switch to half. Above 42% and below 75%, switch to a third. Otherwise maximize to the edges. Disable this action for floating windows so their neighboring columns stay put.

F1 toggles the dedicated Ghostty, F2 maximizes, F3 pairs with next, F4 pairs with previous, F5 toggles Overview. Existing Niri bindings and scripts stay in place during migration. The bar must remain optional for keyboard users.

### Layout rules

1. Track windows by Niri ID for the lifetime of one compositor connection. Determine output and workspace before sorting by column, tile and ID. Show the usual workspace even while the dedicated F1 terminal is up. Hide `niri.f1.ghostty` and `xwaylandvideobridge`, leaving ordinary Ghostty windows visible. Keep floats reachable in a distinct trailing group. Exclude them from column arithmetic.
2. Default to the active workspace on each output. Count workspaces with visible apps and show a compact chooser when there is more than one. Exclude the empty reserve and any workspace that holds only the F1 terminal or other hidden windows. If ordinary apps share `terminal` with Ghostty, keep them reachable even while F1 has focus.
3. **Example** — `[A B] [C] [D]` represents three columns, with A and B stacked. Dropping D between B and C yields `[A B] [D] [C]`. The target is column 2, even though the pointer passed two buttons. Use the full layout, including hidden tiled columns, to translate the visible anchor into Niri's one-based index.
4. The first Shift+click implementation accepts two single-window tiled columns on the same workspace. Bring the chosen column beside the focused one, size each to 50%, then restore focus. Disable unsupported choices with an explanation. Extend to stacks by explicitly detaching the selected members. Retain the existing F3/F4 helper until its stack behavior is covered.
5. Prefer actions with an explicit ID. Serialize focus-dependent actions on a separate request connection. Validate the intended focus and layout before each dependent move, re-read on ambiguity and stop on conflicting user input, window closure, timeout or output removal. A sequence can partly succeed. Reconcile from Niri and never retry a toggle blindly.
6. For undo, keep one in-memory snapshot of affected IDs, their order, widths and original focus. Offer it only while the resulting layout still matches. Restore only fields we can verify. Niri 26.04 does not identify every maximize or tab state in window snapshots.

The strip models **order**, not exact visibility. On the current session, tiled windows reported column and tile dimensions but no `tile_pos_in_workspace_view`. A future minimap can show relative widths. Only draw a precise viewport if Niri supplies reliable coordinates. [Niri WindowLayout](https://docs.rs/niri-ipc/26.4.0/niri_ipc/struct.WindowLayout.html)

## Panels and controls

A module supplies a compact indicator, tooltip, actions and optional panel. All read the same state. The combined Quick Settings view uses the same controls as individual panels. A green dot after the name means the radio is enabled, gray means disabled, and `?` means unknown. Show connection status separately.

| Module | Bar and interactions to preserve |
| --- | --- |
| Bluetooth | State and connection count. Left opens known devices, connected first, then paired, then other known devices. Right opens all Quick Settings. Keep Blueman for pairing until the replacement is proven. |
| Tray | Keep application activation, menu, secondary-click and scroll behavior. Applets remain independent of Oniniri's device panels. |
| Sound | Output level and icon only. Left opens input/output device selection, levels and independent mute controls. Scroll adjusts output, right toggles output mute, middle raises GNOME Sound Settings or opens it. Preserve Bluetooth profile changes and show unavailable inputs honestly. |
| Network | Signal number followed by Wi-Fi or cell icon. Hover shows full SSID and band or carrier and radio technology. Show wired or disconnected states. Left-click opens Network with independent Wi-Fi and mobile data controls, saved profiles, available networks and VPNs. Right-click opens the existing nm-applet menu when available and otherwise opens Network. Hide the duplicate tray icon while the menu is accessible here. |
| Brightness | Level and sun icon. Wide −/+ controls with hover feedback adjust 20 percentage points, clamped to 1–100. Scroll makes smaller changes. Only explicit input may write a level. A zero reading on screen-off, resume or a UI refresh must never write back. |
| Power | Show the battery percentage, profile icon and a green dot only while charging. Click for battery details, power profiles, idle inhibition, refresh rates supported by this display at its current resolution and confirmed session actions. End with aggregate usage, temperature, load averages and per-core meters. Cache the core IDs to reserve space for the meters and sample utilization only while Power is open. Right-click cycles profiles backwards. Middle-click toggles remaining time. |
| Clock | Black background, 12-hour time with AM/PM and no leading zero on hours. Left opens a navigable month calendar with Today, right toggles the date. Hover shows the full date. |
| Speed | Far right. Two compact 10 px lines, download above upload, five-second samples, individual interfaces on hover. Use elapsed time and reset baselines on resume, counter reset or interface replacement. |

Apply brightness and audio changes during pointer drags. Limit intermediate writes and apply the final value on release. Cancel an active audio drag when its device changes.

Power controls a Wayland idle inhibitor bound to each bar surface. Dismissing the panel leaves inhibition in effect. Release it when disabled, when Power is removed or when the surface closes. Leave locking before suspend to swayidle.

Omit the percent sign on compact battery, signal, sound and brightness readings. Keep it in the battery tooltip and Power panel. Preserve the current interface list in the local profile.

```toml
# Proposed ~/.config/oniniri/config.toml
[bar]
height = 30
button_min_width = 80
right = ["tray", "sound", "bluetooth", "network",
         "brightness", "power", "clock", "speed"]

[speed]
interval_seconds = 5
interfaces = ["wlp0s20f3", "ppp0", "wwp0s20f0u5u3i1",
              "enp0s20f0u1", "enp0s20f0u1u4", "enp0s20f0u1u3u2"]
```

Do not count the VPN tunnel a second time. Distinguish a missing interface from a working link carrying zero bytes. Test mobile broadband with Wi-Fi enabled but disconnected and a VPN active.

### One popup controller

- Own a single open panel, keyed by output and module, with a generation number for asynchronous replies. A different click switches views. The same trigger toggles closed. Escape, close, focus loss and output removal dismiss it.
- Anchor to the click in **output-local logical pixels**. Start at 380 px wide, 6 px below the bar, clamped to the work area on both axes. For keyboard activation use the module center. Scroll long content internally. Use an overlay surface with on-demand keyboard focus. No second reserved strip.
- Route trigger presses and popup dismissal through one controller. A blur caused by pressing the same module must not reopen it on release. Test both event orders, including a deliberate fast reopen. Prefer gesture identity over the GTK prototype's 200 ms workaround. If GPUI hides event identity, test a bounded fallback on that output and trigger only.
- Closing a panel cancels its timers and discards stale results. An in-flight device write may finish. Reflect the confirmed state without reopening the panel. Never present a stale command as a new click.

## Implementation

```text
 Niri event socket     system/session D-Bus     audio + kernel counters
         │                     │                          │
         └───────────── services and adapters ─────────────┘
                               │ typed updates
                      state + layout decisions
                               │ changed views
                 GPUI bars, menus and popup controller
                               │ typed user actions
                       serialized command queues
                               └──► Niri request socket / device services
```

Use one Rust workspace. Keep state, layout math, command planning and protocol fixtures free of GPUI types. Keep Wayland and rendering details behind the UI boundary. Begin with modules in one binary and extract crates only for actual sharing. The GPUI foreground thread handles input and painting. A Tokio runtime handles sockets and timers. Bounded workers handle blocking reads and image decoding. Merge redundant display updates while preserving ordered commands, error events and input edges.

| Area | Contract |
| --- | --- |
| Niri | Pin `niri-ipc = "=26.4.0"` for the current compositor. One [event stream](https://niri-wm.github.io/niri/IPC.html) supplies initial snapshots and ordered changes. Wait for workspace and window snapshots before rendering tasks. Query outputs separately on startup, display changes, mode changes and wake. Ignore unknown event kinds safely. On disconnect invalidate pending gestures and rebuild from fresh snapshots with capped backoff. |
| Displays | One GPUI layer surface per mapped output. Match by connector when possible, corroborate with logical geometry and scale, and avoid guessing between identical monitors. Use platform display events and logind resume signals. Recheck connector and logical bounds before a cross-output drop. [GPUI layer options](https://github.com/zed-industries/gpui/blob/272c7ad7bb4aa21169708ff14cc08f085d72d1af/crates/gpui/src/platform/layer_shell.rs) |
| Devices | Share NetworkManager, ModemManager, BlueZ, UPower and power-profile subscriptions using zbus. Follow service owner changes and resubscribe. Use PipeWire's PulseAudio interface for routing, mute and volume. Read backlight changes from the device and use a supported user-session control path for writes. Treat unavailable, pending and failed distinctly. |
| Configuration | One typed module registry supplies defaults, validation, rendering and action names. Watch the parent directory for editor renames. Debounce saves, validate before applying, keep the last good config on failure, and reload only affected modules. Proposed `oniniri check` validates without opening a surface. Never rewrite Niri config automatically. |
| Input | Share one action dispatcher between pointer gestures and a proposed `oniniri ctl` CLI for Niri bindings. Accept typed commands such as `split next`, `split previous`, `cycle-width` and `panel calendar` over a user-only runtime socket. No arbitrary shell command endpoint. Preserve external shortcuts if the UI exits. |

### Desktop backend

Oniniri supports Niri and Sway. The entry point calls `desktop::detect` once after local commands such as `check` have returned. A backend supplies one worker for all outputs and the command used by the confirmed logout action. The runtime owns the worker lifetime, panel settings, resume notifications and the bounded queue shared by clicks and CLI commands.

Each backend owns its native data structures, IPC, reconnection and validation. The Niri adapter in `src/desktop/niri/` translates columns and tiles into a display-ordered task list. The Sway adapter in `src/desktop/sway/` traverses tiled and floating containers in tree order. It subscribes before reading the initial tree and outputs. A dedicated reader handles Sway events while a second socket handles requests. A short batching interval combines event bursts, and the worker reads fresh geometry before and after actions. An IPC disconnect clears the published tasks. A new connection generation rejects controls from the previous session, even when a container ID is reused.

* Publish a `Screen` per output with the connector name, logical bounds, focus, connection epoch and ordered tasks. Treat task and workspace IDs as opaque. A focus revision preserves focus changes through coalesced updates.
* Support `focus` and `close` by ID. Supply window menus under `window-<id>` and build their rows from valid actions. Supply workspace and mode buttons only when supported.
* Revalidate commands at execution time, particularly after a reconnect or layout change. An epoch of zero is reserved for untargeted or CLI requests that require fresh validation. A UI capability describes what to offer and cannot guarantee a later operation will succeed.

The task strip sends these optional gestures through `Service::Desktop`. The adapter advertises support through `TaskActions` on each task. Paired gestures require both tasks to support the operation.

| Gesture | Command | Target |
| --- | --- | --- |
| Click the focused task or double-click | `cycle` or `maximize` | Window ID |
| Drop at an edge or in the middle | `move-before`, `move-after` or `stack` | Source and destination IDs joined by a comma |
| Split using Shift or the split control | `split`, `split-right` or `split-below` | Partner ID with the original focus ID in `input` |

The runtime test `injected_desktop_publishes_ordered_tasks_and_receives_shared_commands` exercises this boundary with a small in-memory backend. Adding another compositor would require implementing its adapter and registering its detection in `src/desktop.rs`. The tray, device services and GPUI surfaces remain shared.

### Tray ownership and recovery

The tray has one owner for the whole session. Run the initial prototype with tray support **off**. In replacement mode claim `org.kde.StatusNotifierWatcher` only after its object is ready. If another watcher owns it, report the conflict and leave it alone.

1. Track StatusNotifierItem registrations by unique D-Bus owner and object path. Support service-name and object-path registration, themed icons, pixmaps, attention state and menu-only items. Resolve names before deduplicating.
2. Render DBusMenu locally. Request `AboutToShow` for lazy menus, apply revisions, handle nested submenus, disabled items, checkmarks, separators and activation. Dispatch ordinary, secondary, context and scroll actions according to each item. Avoid duplicate activation after a timeout.
3. Drop items and cancel requests when an owner disappears. Rebuild subscriptions after session-bus reconnect. Bound request times, tree depth, item counts, pixmap bytes and retry work. Test late registration, re-registration and applets that fail to reappear after watcher restart. Surface missing items without restarting unrelated apps.
4. Keep announcements and diagnostics minimal. Never log window titles, notification contents, clipboard contents or Wi-Fi secrets. Use NetworkManager's credential handling. Treat all labels as text. No clipboard history or raw keyboard access.

### Existing code and migration

| Existing work | Carry forward |
| --- | --- |
| `~/waybar-network` | Keep the Rust D-Bus selection logic, WWAN handling, interface counters and formatting tests. Separate readings from Waybar JSON and Pango markup. |
| `~/scratch/quick-settings` | During the prototype call `panel.sh <page> <x> <connector>` as a compatibility bridge. Replace one page at a time. Preserve device behavior and tests. Retire the separate GTK UI and device daemon only after equivalent functionality is live. |
| `~/niri_window_buttons` | Use the existing column ordering, focus, context menu and drag behavior as acceptance tests. Implement hit testing and rendering in GPUI. |
| `~/.config/niri` and `~/.config/waybar` | Use `split-columns.py`, `cycle-width.py`, `focus-ghostty.sh` and `refresh-rate.py` as behavioral references. Replace bindings independently after testing. Keep the originals for rollback. |

## Delivery and acceptance

| Stage | Demonstration required before moving on |
| --- | --- |
| 1. GPUI feasibility | In a nested or separate test session, reserve exactly 30 logical pixels and open a calendar under either end of the bar. Verify 160% scaling, 60/120 Hz, fullscreen, Overview, modifier clicks without keyboard focus, same-click dismissal and idle-inhibitor support. Confirm no continuous redraws at rest. Resolve any GPUI protocol gaps here. |
| 2. Window strip | Replay Niri fixtures headlessly. Demonstrate equal widths, overflow, focus, F2-style maximize, width cycling, arbitrary splits and column drag. Test a window closing mid-drag, stacked siblings, hidden entries, mixed scale and unplug during drag. |
| 3. Tray proof | Use a private test bus and fake items first. Test an application that waits for the watcher at startup, along with nm-applet, Blueman and Steam. Verify cold login, dynamic menus, app restart, bar restart and resume. A broken network menu blocks switching. |
| 4. Daily controls | Port all right-side modules and panels. Verify the calendar across a year boundary, the mic with a Bluetooth profile change, LTE with VPN, suspend at low and high brightness, and that idle inhibition never bypasses locking before sleep. |
| 5. Trial and rollback | Keep autostart untouched. Record the working Waybar launch method. For a temporary handoff, stop the existing bar, verify tray ownership is free, start Oniniri and check applets. On failure exit Oniniri, restore Waybar and verify the watcher, applets, shortcuts and popups. Change startup only after a successful trial and explicit cutover decision. |

**Power and responsiveness.** Compare the whole existing bar, plugins, network helpers and Quick Settings processes against the whole candidate, including any temporary helpers. The earlier 42 MiB and 0.008% of one CPU core measured the hidden Quick Settings service alone. Use matched brightness, output mode, radio state and workload. Repeat idle and active trials at both refresh rates. Record proportional memory, CPU time, wakeups, GPU activity, battery discharge over sufficiently long unplugged runs, and cold/warm click-to-first-frame latency. Compare medians and run-to-run variation. Investigate regressions before switching.

At rest, use signal-driven updates, minute-aligned clock ticks, and the five-second throughput sample. Cancel hidden panel timers, redraw only on visible changes and refresh after resume. No optimistic battery savings are assumed.

**After parity.** Add one-step undo, explicit stack/tab drop targets, multi-window selection and cross-monitor dragging. For a cross-monitor drop, first identify the destination output and active workspace, then compute the insertion index there. Cancel on an ambiguous target. Follow with sharing indicators tied to the actual [Niri cast target](https://niri-wm.github.io/niri/Screencasting.html), display profiles with timed rollback, optional screenshot actions and generalized F1 scratchpads. Keep the strip useful without enabling any of these extras.
