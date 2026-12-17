#!/usr/bin/env bash
# Run with the path to a compiled Oniniri binary. No commands are sent to an
# inherited compositor, system bus, audio server or session bus.
set -euo pipefail
app=$(realpath "${1:-target/debug/oniniri}")
test -x "$app"
for cmd in niri sway swaymsg dbus-run-session alacritty jq wlrctl wtype busctl grim cksum python3; do
    command -v "$cmd" >/dev/null || { echo "Missing test dependency $cmd" >&2; exit 1; }
done

root=$(mktemp -d)
trap 'if [[ -z ${KEEP_LOGS:-} ]]; then rm -rf "$root"; else echo "Test directory $root"; fi' EXIT
cd "$root"
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET NIRI_SOCKET SWAYSOCK I3SOCK DBUS_SESSION_BUS_ADDRESS
export XDG_RUNTIME_DIR=$root HOME=$root/home XDG_CONFIG_HOME=$root/config
export XDG_CACHE_HOME=$root/cache XDG_DATA_HOME=$root/data XDG_STATE_HOME=$root/state
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=$root/missing PULSE_SERVER=unix:$root/no-pulse
export WLR_BACKENDS=headless WLR_HEADLESS_OUTPUTS=1 WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1
export LIBGL_ALWAYS_SOFTWARE=1 XDG_SESSION_TYPE=wayland
mkdir -p "$HOME" config/oniniri
# Use an empty activation directory. In particular, never start login services.
/usr/bin/cat >private.conf <<'EOF'
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <policy context="default">
    <allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/>
  </policy>
</busconfig>
EOF
/usr/bin/cat >niri.kdl <<'EOF'
hotkey-overlay { skip-at-startup; }
layout { gaps 0; }
animations { off; }
gestures {
    hot-corners { off; }
}
prefer-no-csd
EOF
echo 'output * mode 2880x1800' >sway.conf
timeout 90 dbus-run-session --config-file="$root/private.conf" -- bash -seu -o pipefail -- "$app" <<'INNER'
app=$1
cleanup() {
    jobs -pr | xargs -r kill 2>/dev/null || true
    wait || true
}
trap cleanup EXIT
trap 'echo "Failed at line $LINENO: $BASH_COMMAND"; tail -n 8 app.log niri.log 2>/dev/null || true' ERR
wait_for() {
    for _ in {1..120}; do
        if "$@"; then return 0; fi
        sleep .05
    done
    echo "Timed out waiting for $*" >&2
    return 1
}
sway --config "$PWD/sway.conf" >sway.log 2>&1 &
outer=$!
wait_for test -S wayland-1
export WAYLAND_DISPLAY=wayland-1 SWAYSOCK=$PWD/sway-ipc.$UID.$outer.sock
# The outer compositor only hosts the test. Offline commands still work
# here, but the bar needs a supported desktop before it starts services.
"$app" check >/dev/null
if timeout 4 "$app" --no-tray >unsupported.log 2>&1; then
    echo 'Unexpected bar startup without a supported desktop' >&2
    exit 1
fi
grep -Fq 'Start Oniniri from a Niri session' unsupported.log
niri -c "$PWD/niri.kdl" >niri.log 2>&1 &
nested=$!
wait_for test -S wayland-2
export WAYLAND_DISPLAY=wayland-2 NIRI_SOCKET=$PWD/niri.wayland-2.$nested.sock
wait_for test -S "$NIRI_SOCKET"
sleep .3
swaymsg 'fullscreen enable' >/dev/null
niri msg output winit scale 1.6
windows() { niri msg -j windows | jq -e "$1" >/dev/null; }
layers() { niri msg -j layers | jq -e "$1" >/dev/null; }
overview_open() { niri msg -j overview-state | jq -e '.is_open' >/dev/null; }
# These blank terminals leave no text below the bar. A header and a single
# loading line fit above y=128. Look for ink in the actual body of the popup
# and re-check that it is still mapped, including after its first focus event.
popup_content() {
    layers 'any(.[]; .namespace=="oniniri-popup")' || return 1
    grim -s 1 -o winit -t ppm - | python3 -c '
import sys
stream = sys.stdin.buffer
assert stream.readline().strip() == b"P6"
w, h = map(int, stream.readline().split())
assert (w, h) == (1800, 1125) and stream.readline().strip() == b"255"
pixels = stream.read()
assert len(pixels) == w * h * 3
lines = (pixels[y*w*3:(y+1)*w*3:3] for y in range(128, 360))
sys.exit(0 if sum(sum(red > 85 for red in row) > 6 for row in lines) >= 5 else 1)
' || return 1
    layers 'any(.[]; .namespace=="oniniri-popup")'
}
no_watcher() {
    local owners
    owners=$(busctl --user --no-pager list) || return 1
    [[ "$owners" != *org.kde.StatusNotifierWatcher* ]]
}
open_window() {
    alacritty --class "$1" --title "$1" -o "colors.primary.background='${2:-#000000}'" -e sleep 85 >"$1.log" 2>&1 &
    wait_for windows "any(.[]; .app_id==\"$1\" and .is_focused)"
}
# F1 can name the only empty workspace at login. Normal windows opened
# there must still be available for the menu and split gestures below.
niri msg action set-workspace-name terminal
# A terminal title update while the context menu is open must not reset
# keyboard selection. Leave the title dynamic for this window.
WAYLAND_DEBUG=client alacritty --class Editor -e bash -c '
    printf "\033]2;Editor\007"
    until test -f "$HOME/rename"; do sleep .1; done
    printf "\033]2;Renamed\007"
    exec sleep 85
' >Editor.log 2>&1 &
wait_for windows 'any(.[]; .app_id=="Editor" and .title=="Editor" and .is_focused)'
niri msg -j workspaces | jq -e 'any(.[]; .is_active and .name=="terminal" and .active_window_id!=null) and any(.[]; .name==null and .active_window_id==null)' >/dev/null
before=$(niri msg -j focused-window | jq '.layout.tile_size[1]')
# Record launcher invocations without starting a real pairing agent.
mkdir bin
printf '#!/bin/sh\necho opened >> "$HOME/blueman-launched"\n' >bin/blueman-manager
chmod +x bin/blueman-manager
export PATH="$PWD/bin:$PATH"
"$app" check
WAYLAND_DEBUG=client "$app" --no-tray >app.log 2>&1 &
bar=$!
wait_for layers 'length==1 and .[0].layer=="Bottom" and .[0].keyboard_interactivity=="None"'
wait_for windows ".[0].layout.tile_size[1] == ($before - 30)"
echo 'Bar reserves 30 logical pixels at 160%'
if "$app" --no-tray >>duplicate.log 2>&1; then exit 1; fi
no_watcher
# Leaving the clock should dismiss its tooltip even after a repaint. A
# quick pass over the clock must also cancel the pending 300 ms timer.
niri msg action set-column-width 100%
wait_for windows 'any(.[]; .app_id=="Editor" and (.layout.tile_size[0]-1800|fabs)<3)'
wlrctl pointer move -4000 -4000
wlrctl pointer move 1735 15
wait_for layers 'any(.[]; .namespace=="oniniri-tooltip")'
sleep .25
tips_opened() { grep -c 'get_layer_surface(.*"oniniri-tooltip"' app.log; }
shown=$(tips_opened)
leave_bar() {
    wlrctl pointer move 0 38
    wait_for layers 'all(.[]; .namespace!="oniniri-tooltip")'
    sleep .7
    layers 'all(.[]; .namespace!="oniniri-tooltip")'
    [[ $(tips_opened) == "$shown" ]]
}
leave_bar
wlrctl pointer click
wait_for grep -Eq 'wl_pointer#[0-9]+\.button\(.*272, 1\)' Editor.log
wlrctl pointer move 0 -38
sleep .08
leave_bar
wlrctl pointer move 0 -38
wait_for layers 'any(.[]; .namespace=="oniniri-tooltip")'
# The fixed-width speed module immediately to the right must replace
# the clock tooltip and dismiss its own tooltip on exit too.
shown=$(tips_opened)
wlrctl pointer move 30 0
new_tip() { [[ $(tips_opened) -gt "$shown" ]]; }
wait_for new_tip
wait_for layers 'any(.[]; .namespace=="oniniri-tooltip")'
shown=$(tips_opened)
leave_bar
niri msg action set-column-width 50%
wait_for windows 'any(.[]; .app_id=="Editor" and (.layout.tile_size[0]-900|fabs)<3)'
echo 'Clock tooltip stayed dismissed after pointer exit and the window received the click'
open_window Files '#127032'
open_window Browser '#123370'
ids=$(niri msg -j windows | jq 'map({key:.app_id,value:.id})|from_entries')
editor=$(jq .Editor <<<"$ids")
files=$(jq .Files <<<"$ids")
browser=$(jq .Browser <<<"$ids")
niri msg action focus-window --id "$editor"
sleep .2
"$app" ctl split "$browser"
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Editor","Browser","Files"] and .[0].is_focused and all(.[0:2][]; (.layout.tile_size[0]-900 | fabs)<3)'
"$app" ctl undo
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Editor","Files","Browser"] and .[0].is_focused'
for width in 600 1800 900; do
    "$app" ctl cycle-width
    wait_for windows "any(.[]; .is_focused and .id==$editor and (.layout.tile_size[0]-$width | fabs)<3)"
done
echo 'Split, undo and width cycle preserved original focus'
"$app" ctl panel calendar
wait_for layers 'any(.[]; .namespace=="oniniri-popup" and .layer=="Overlay")'
wait_for popup_content
"$app" ctl panel calendar
wait_for layers 'all(.[]; .namespace!="oniniri-popup")'
wlrctl pointer move -4000 -4000
wlrctl pointer move 1735 13
sleep .3
wlrctl pointer click
wait_for popup_content
wlrctl pointer click
sleep .35
wait_for layers 'all(.[]; .namespace!="oniniri-popup")'
echo 'Pointer opens and dismisses the clock panel'
# Locate the per-core tracks and bottom of the panel. Count both parts of
# each track so loading, idle and fully busy cores use the same test.
power_meters() {
    grim -s 1 -g '1390,390 410x640' -t ppm - | python3 -c '
import sys
s = sys.stdin.buffer
assert s.readline().strip() == b"P6"
assert s.readline().split() == [b"410", b"640"] and s.readline().strip() == b"255"
pixels = s.read()
width = 410 * 3
colors = (bytes.fromhex("39485c"), bytes.fromhex("63e1a2"))
minimum = 240 if int(sys.argv[1]) >= 2 else 120
rows = [pixels[i:i+width] for i in range(0, len(pixels), width)]
tracks = [y for y, row in enumerate(rows) if sum(row.count(c) for c in colors) >= minimum]
if len(tracks) < 3:
    sys.exit(1)
background = bytes.fromhex("191f29")
bottom = max(y for y, row in enumerate(rows) if row.count(background) > 50)
if sys.argv[2]:
    # The right-aligned percentage above the first track is much narrower
    # than "Loading…", even for 100%. Do not compare two loading frames.
    y = tracks[0]
    left = next(x for x in range(410) if rows[y][3*x:3*x+3] in colors)
    ink = [x for x in range(left+70, left+150)
           if any(r[3*x] > 142 for r in rows[y-24:y-7])]
    if not ink or max(ink)-min(ink) > 44 or bottom != int(sys.argv[2]):
        sys.exit(1)
print(bottom)
' "$(grep -c '^cpu[0-9]' /proc/stat)" "${1:-}"
}
panel_title() { grim -s 1 -g '1428,54 135x24' -t ppm - | cksum; }
for page in main network wifi mobile bluetooth audio power brightness; do
    "$app" ctl panel "$page"
    echo "Testing $page"
    wait_for popup_content
    if [[ $page == main ]]; then
        # The clicked Network tile disappears when the surface switches
        # pages. Escape below must still work without another pointer press.
        title=$(panel_title)
        wlrctl pointer move -4000 -4000
        wlrctl pointer move 1500 120
        sleep .1
        wlrctl pointer click
        sleep .4
        wait_for popup_content
        [[ $(panel_title) != "$title" ]]
    elif [[ $page == power ]]; then
        # The first full frame must already reserve room for all the cores.
        initial=$(power_meters)
        sleep 1
        wait_for power_meters "$initial" >/dev/null
        echo "Power kept its height when CPU percentages appeared"
    fi
    wtype -k Escape
    wait_for layers 'all(.[]; .namespace!="oniniri-popup")'
done
echo 'All settings pages rendered and dismissed'
wlrctl pointer move -4000 -4000
wlrctl pointer move 100 15
wlrctl pointer click right
wait_for popup_content
sleep .4
popup_content
wtype -k Escape
wait_for layers 'all(.[]; .namespace!="oniniri-popup")'
echo 'Window menu closed on Escape'
niri msg action toggle-overview
wait_for overview_open
niri msg action toggle-overview
niri msg action fullscreen-window
wait_for windows 'any(.[]; .is_focused and .layout.tile_size[1]==1125)'
niri msg action fullscreen-window
wait_for windows "any(.[]; .is_focused and .layout.tile_size[1]==($before - 30))"
echo 'Overview and fullscreen toggles passed'
# An old idle-only bar should now have a Power button. The inhibitor belongs
# to the bar surface, so closing Power must not release it.
printf '[bar]\nright = ["idle"]\n' >config/oniniri/config.toml
sleep .65
open_power() {
    wlrctl pointer move -4000 -4000
    wlrctl pointer move 1785 15
    wlrctl pointer click
    wait_for popup_content
    wait_for power_meters >/dev/null
    wlrctl pointer move -165 195
}
open_power
! grep -q '\.create_inhibitor(' app.log || exit 1
wlrctl pointer click
wait_for grep -q '\.create_inhibitor(' app.log
inhibitor=$(sed -nE 's/.*\.create_inhibitor\(new id (zwp_idle_inhibitor_v1#[0-9]+),.*/\1/p' app.log | tail -1)
test -n "$inhibitor"
wtype -k Escape
wait_for layers 'all(.[]; .namespace!="oniniri-popup")'
sleep .25
if grep -Fq "$inhibitor.destroy(" app.log; then
    echo 'Idle inhibitor released on dismissal of Power' >&2
    exit 1
fi
echo 'Idle inhibitor acquired in Power and retained after dismissal'
mark=$(wc -l <app.log)
inhibitor_released() {
    tail -n +"$((mark+1))" app.log | grep -F "$inhibitor.destroy(" >/dev/null
}
open_power
wlrctl pointer click
wait_for inhibitor_released
# Toggle again to check release on removal of the Power module.
mark=$(wc -l <app.log)
wlrctl pointer click
new_inhibitor() {
    tail -n +"$((mark+1))" app.log | grep '\.create_inhibitor(' >/dev/null
}
wait_for new_inhibitor
inhibitor=$(sed -nE 's/.*\.create_inhibitor\(new id (zwp_idle_inhibitor_v1#[0-9]+),.*/\1/p' app.log | tail -1)
test -n "$inhibitor"
mark=$(wc -l <app.log)
printf '[bar]\nheight = 40\nright = ["clock", "tray"]\n' >config/oniniri/config.toml
wait_for windows ".[0].layout.tile_size[1] == ($before - 40)"
no_watcher
wait_for inhibitor_released
echo 'Turning off idle inhibition and removing Power each released the inhibitor'
echo 'invalid' >config/oniniri/config.toml
sleep .5
windows ".[0].layout.tile_size[1] == ($before - 40)"
rm config/oniniri/config.toml
wait_for windows ".[0].layout.tile_size[1] == ($before - 30)"
echo 'Calendar toggle and last-good configuration passed'
# A full-width strip gives deterministic hit targets independent of fonts.
printf '[bar]\nright = []\n' >config/oniniri/config.toml
niri msg action set-window-width --id "$editor" 40%
niri msg action set-window-width --id "$browser" 60%
original='sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Editor","Files","Browser"] and .[0].is_focused and ((.[0].layout.tile_size[0]-720|fabs)<3) and ((.[2].layout.tile_size[0]-1080|fabs)<3)'
wait_for windows "$original"
sleep .65
# Each button spans 600 logical pixels. Check the painted edge independently
# of the hover fill and split glyph, including after a focus-triggered redraw.
strip_matches() {
    grim -s 1 -g '0,0 1800x30' -t ppm - | python3 -c '
import sys
s = sys.stdin.buffer
assert s.readline().strip() == b"P6"
assert s.readline().split() == [b"1800", b"30"] and s.readline().strip() == b"255"
data = s.read()
def pixel(x, y):
    i = 3 * (1800 * y + x)
    return tuple(data[i:i+3])
def yellow(x, y):
    r, g, b = pixel(x, y)
    return r > 200 and g > 155 and b < 140
active, hover = map(int, sys.argv[1:])
for i in range(3):
    for x in (600*i + 2, 600*i + 300, 600*i + 597):
        if any(yellow(x, y) != (i == active) for y in (0, 1)) or yellow(x, 2):
            sys.exit(1)
# Hovering a task reveals the gray split button. Hovering the button
# itself lightens it. Both the fill and the glyph must clear on exit.
other = 1500 if active == 0 else 300
idle = pixel(other, 15)
fill = pixel(800, 15) != idle
expected = [idle, (65, 74, 86), (84, 94, 107)][hover]
sample = pixel(1180, 5)
matches = all(abs(a - b) <= 5 for a, b in zip(sample, expected))
sys.exit(0 if fill == bool(hover) and matches else 1)
' "$1" "$2"
}
wlrctl pointer move -4000 -4000
wlrctl pointer move 950 75
wait_for strip_matches 0 0
for pass in 1 2; do
    wlrctl pointer move 0 -60
    wait_for strip_matches 0 1
    wlrctl pointer move 238 0
    wait_for strip_matches 0 2
    wlrctl pointer move 0 60
    wait_for strip_matches 0 0
    wlrctl pointer move -238 0
done
niri msg action focus-window --id "$browser"
wait_for strip_matches 2 0
niri msg action focus-window --id "$editor"
wait_for strip_matches 0 0
echo 'Task focus edge followed focus and hover cleared on exit and re-entry'
# At 18 px a centered 16 px icon overlaps the stripe. The top of the icon
# must stay blue while the adjacent background shows the yellow indicator.
echo '<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="#1188ee"/></svg>' >"$HOME/editor.svg"
printf '[bar]\nheight = 18\nright = []\n[icons]\nEditor = "%s/editor.svg"\n' "$HOME" >config/oniniri/config.toml
compact_icon_visible() {
    grim -s 1 -g '0,0 100x18' -t ppm - | python3 -c '
import sys
s = sys.stdin.buffer
assert s.readline().strip() == b"P6"
assert s.readline().split() == [b"100", b"18"] and s.readline().strip() == b"255"
row = s.read()[300:600]
sys.exit(0 if row[15*3+2] > 190 and row[80*3] > 200 else 1)
'
}
# At 160%, 18 logical pixels round to 29 physical pixels (18.125 logical).
wait_for windows "any(.[]; .id==$editor and ((($before - .layout.tile_size[1])*1.6|round)==29))"
wait_for compact_icon_visible
printf '[bar]\nright = []\n' >config/oniniri/config.toml
wait_for windows "any(.[]; .id==$editor and .layout.tile_size[1]==($before - 30))"
echo 'Compact task icon painted above the focus edge'
# Niri can restore the pre-F2 view even when IPC reports the right
# column order and sizes. Check the actual clients across both halves.
visible_pair() {
    grim -s 1 -g "0,${3:-600} 1800x2" -t ppm - | python3 -c '
import sys
s = sys.stdin.buffer
assert s.readline().strip() == b"P6"
assert s.readline().split() == [b"1800", b"2"] and s.readline().strip() == b"255"
row = s.read(1800 * 3)
def client(x):
    r, g, b = row[3*x:3*x+3]
    if g > max(r, b) + 35: return "Files"
    if b > max(r, g) + 35: return "Browser"
    if r > max(g, b) + 50: return "Lower"
    return "Editor" if max(r, g, b) < 60 else "unknown"
sys.exit(0 if all(client(x) == sys.argv[1 + x//900] for x in range(50,1800,100)) else 1)
' "$1" "$2"
}
niri msg action set-window-width --id "$editor" 50%
niri msg action set-window-width --id "$files" 50%
niri msg action set-window-width --id "$browser" 100%
wait_for visible_pair Editor Files
niri msg action focus-window --id "$files"
wait_for visible_pair Editor Files
niri msg action maximize-window-to-edges --id "$files"
wait_for visible_pair Files Files
wlrctl pointer move -4000 -4000
wlrctl pointer move 1788 14
sleep .2
wlrctl pointer click
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Editor","Files","Browser"] and .[1].is_focused and all(.[]; (.layout.tile_size[0]-900|fabs)<3)'
wait_for visible_pair Files Browser
"$app" ctl undo
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | .[1].is_focused and all(.[1:3][]; (.layout.tile_size[0]-1800|fabs)<3)'
niri msg action focus-window --id "$editor"
niri msg action set-window-width --id "$editor" 40%
niri msg action set-window-width --id "$files" 50%
niri msg action set-window-width --id "$browser" 60%
wait_for windows "$original"
echo 'Splitting after F2 revealed the selected pair instead of the previous left neighbor'
# Adjust the unfocused Files tile without closing the menu between steps.
files_size() {
    windows "any(.[]; .id==$files and (.layout.tile_size[0]-$1|fabs)<3 and (.layout.tile_size[1]-$2|fabs)<3)" &&
        layers 'any(.[]; .namespace=="oniniri-popup")'
}
wlrctl pointer move -4000 -4000
wlrctl pointer move 720 14
wlrctl pointer click right
wait_for popup_content
sleep .2
wtype -k Down -k Down -k Left
wait_for files_size 810 1095
wtype -k Left
wait_for files_size 720 1095
wtype -k Right -k Right
wait_for files_size 900 1095
wtype -k Down -k Left
wait_for files_size 900 1040
wtype -k Right
wait_for files_size 900 1095
# The height controls are the third row, centered at y=119. Use the
# mouse for a second round trip through the same menu.
wlrctl pointer move -4000 -4000
wlrctl pointer move 850 119
wlrctl pointer click
wait_for files_size 900 1040
wlrctl pointer move 74 0
wlrctl pointer click
wait_for files_size 900 1095
wtype -k Escape
wait_for layers 'all(.[]; .namespace!="oniniri-popup")'
wait_for windows "$original"
echo 'Menu size controls adjusted the selected column and row without transferring focus'
wlrctl pointer move -4000 -4000
wlrctl pointer move 1788 14
sleep .38
wlrctl pointer click
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Editor","Browser","Files"] and .[0].is_focused and all(.[0:2][]; (.layout.tile_size[0]-360 | fabs)<3)'
"$app" ctl undo
wait_for windows "$original"
echo 'Pointer split divided a 720 px column into two 360 px columns and Undo restored both'
# Reverse the anchor. The left-hand partner moves toward Browser, the
# focused right-hand window stays put, and the unrelated middle column
# must still be present when the original widths and order are restored.
niri msg action focus-window --id "$browser"
wait_for windows "any(.[]; .id==$browser and .is_focused)"
wait_for strip_matches 2 0
wlrctl pointer move -4000 -4000
wlrctl pointer move 588 14
sleep .15
wlrctl pointer click
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Files","Browser","Editor"] and .[1].is_focused and all(.[1:3][]; (.layout.tile_size[0]-540 | fabs)<3)'
"$app" ctl undo
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Editor","Files","Browser"] and .[2].is_focused and ((.[0].layout.tile_size[0]-720|fabs)<3) and ((.[2].layout.tile_size[0]-1080|fabs)<3)'
echo 'Pointer split placed a left-hand partner to the right and retained focus'
# The original full-screen pairing command keeps the old relative order.
"$app" ctl split "$editor"
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Files","Editor","Browser"] and .[2].is_focused and all(.[1:3][]; (.layout.tile_size[0]-900 | fabs)<3)'
"$app" ctl undo
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Editor","Files","Browser"] and .[2].is_focused and ((.[0].layout.tile_size[0]-720|fabs)<3) and ((.[2].layout.tile_size[0]-1080|fabs)<3)'
echo 'Reverse split and undo retained right-hand focus'
# The first enabled entry on Editor's context menu is Focus. Opening
# the menu alone must not change the active window.
wlrctl pointer move -4000 -4000
wlrctl pointer move 120 14
wlrctl pointer click right
wait_for popup_content
sleep .3
wtype -k Down
touch "$HOME/rename"
wait_for windows "any(.[]; .id==$editor and .title==\"Renamed\")"
sleep .35
wtype -k Return
wait_for layers 'all(.[]; .namespace!="oniniri-popup")'
wait_for windows "any(.[]; .id==$editor and .is_focused)"
echo 'Window menu selection survived a title change between Down and Enter'
# A right-click on the glyph divides the focused column horizontally,
# even if this column previously had a manual height and tabbed display.
niri msg action set-window-height 65%
niri msg action set-column-display tabbed
wlrctl pointer move -4000 -4000
wlrctl pointer move 1788 14
sleep .25
wlrctl pointer click right
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Editor","Browser","Files"] and .[0].is_focused and .[0].layout.pos_in_scrolling_layout==[1,1] and .[1].layout.pos_in_scrolling_layout==[1,2] and all(.[0:2][]; (.layout.tile_size[0]-720|fabs)<3 and (.layout.tile_size[1]-547.5|fabs)<3)'
layers 'all(.[]; .namespace!="oniniri-popup")'
# Resize the lower row while the upper row owns the original focus.
wlrctl pointer move -4000 -4000
wlrctl pointer move 720 14
wlrctl pointer click right
wait_for popup_content
sleep .2
wlrctl pointer move 130 105
wlrctl pointer click
wait_for windows "any(.[]; .id==$browser and (.layout.tile_size[1]-493|fabs)<3) and any(.[]; .id==$editor and (.layout.tile_size[1]-602|fabs)<3)"
wtype -k Escape
wait_for windows "any(.[]; .id==$editor and .is_focused)"
niri msg action expel-window-from-column
niri msg action focus-window --id "$browser"
niri msg action move-column-to-index 3
niri msg action set-window-width 60%
niri msg action focus-window --id "$editor"
niri msg action reset-window-height
wait_for windows "$original"
echo 'Right-click on the split control kept the column width and placed the partner below'
# With five 360px buttons, split the second tile (Files), then stack the
# last tile under Browser. Bringing Lower past Neighbor must not scroll
# Files off the left of the screen. Verify both rows, not just IPC order.
niri msg action focus-window --id "$browser"
open_window Neighbor '#554411'
open_window Lower '#982527'
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Editor","Files","Browser","Neighbor","Lower"]'
niri msg action focus-window --id "$files"
niri msg action maximize-window-to-edges --id "$files"
wait_for visible_pair Files Files
wlrctl pointer move -4000 -4000
wlrctl pointer move 1068 14
sleep .2
wlrctl pointer click
wait_for visible_pair Files Browser
wlrctl pointer move -168 0
wlrctl pointer click
wait_for windows "any(.[]; .id==$browser and .is_focused)"
wlrctl pointer move 888 0
sleep .2
wlrctl pointer click right
wait_for windows 'sort_by(.layout.pos_in_scrolling_layout) | map(.app_id)==["Editor","Files","Browser","Lower","Neighbor"] and .[2].is_focused and .[3].layout.pos_in_scrolling_layout==[3,2] and all(.[2:4][]; (.layout.tile_size[1]-547.5|fabs)<3)'
wait_for visible_pair Files Browser 300
wait_for visible_pair Files Lower 850
for name in Lower Neighbor; do
    niri msg action close-window --id "$(niri msg -j windows | jq -r --arg name "$name" '.[]|select(.app_id==$name)|.id')"
done
wait_for windows 'length==3'
niri msg action focus-window --id "$editor"
echo 'Stacking beneath the right half kept both halves in view'
# Also exercise the dedicated F1 workspace. A task menu takes keyboard
# focus, but the strip must still show the apps on the ordinary workspace.
niri msg action unset-workspace-name terminal
niri msg action set-workspace-name --workspace 2 terminal
niri msg action focus-workspace terminal
open_window niri.f1.ghostty
sleep .35
wlrctl pointer move -4000 -4000
wlrctl pointer move 100 15
wlrctl pointer click right
wait_for popup_content
sleep .4
popup_content
wtype -k Escape
wait_for layers 'all(.[]; .namespace!="oniniri-popup")'
wait_for windows 'any(.[]; .app_id=="niri.f1.ghostty" and .is_focused)'
wlrctl pointer click
wait_for windows "any(.[]; .id==$editor and .is_focused)"
echo 'F1 preserved the ordinary task menu and click target across popup focus'
# Exercise built-in panel tooltips separately from the bar's overlay layer.
# Sample the band between the first row and the adapter status, under the
# tooltip but outside the button's own hover highlight.
printf '[bar]\nright = ["bluetooth"]\n' >config/oniniri/config.toml
sleep .6
wlrctl pointer move -4000 -4000
"$app" ctl panel bluetooth
wait_for layers 'any(.[]; .namespace=="oniniri-popup")'
sleep .4
tip_band() { grim -s 1 -g '1430,142 270x6' -t ppm - | cksum; }
clear_band=$(tip_band)
tip_painted() {
    local current
    current=$(tip_band) || return 1
    [[ "$current" != "$clear_band" ]]
}
for pass in 1 2; do
    wlrctl pointer move -4000 -4000
    wlrctl pointer move 1705 126
    wait_for tip_painted
    wlrctl pointer move -450 35
    sleep .8
    [[ $(tip_band) == "$clear_band" ]]
done
wlrctl pointer move 450 -35
sleep .1
wlrctl pointer click
wait_for test -s "$HOME/blueman-launched"
test "$(cat "$HOME/blueman-launched")" = opened
wtype -k Escape
wait_for layers 'all(.[]; .namespace!="oniniri-popup")'
echo 'Popup tooltips cleared on exit, reappeared on return and Open Blueman launched once'
# On a 960x600 logical output the window menu cannot fit all actions.
# Check both horizontal edges of the selected row's green outline, so
# partially clipped or invisible keyboard selections fail this test.
printf '[bar]\nright = []\n' >config/oniniri/config.toml
# Bring the virtual pointer inside the future output bounds before
# shrinking the display. The Blueman button was at x=1705.
wlrctl pointer move -4000 -4000
sleep .1
niri msg output winit scale 3
sleep .8
wlrctl pointer move -4000 -4000
wlrctl pointer move 440 14
wlrctl pointer click right
wait_for layers 'any(.[]; .namespace=="oniniri-popup")'
sleep .4
selection_visible() {
    grim -s 1 -g '440,36 232x564' -t ppm - | python3 -c '
import sys
stream = sys.stdin.buffer
assert stream.readline().strip() == b"P6"
w, h = map(int, stream.readline().split())
assert (w, h) == (232, 564) and stream.readline().strip() == b"255"
rows = []
for y in range(h):
    data = stream.read(w * 3)
    if sum(r < 150 and g > 145 and g > b + 20 for r, g, b in zip(data[::3], data[1::3], data[2::3])) > 100:
        rows.append(y)
visible = rows and rows[-1] - rows[0] >= 25
sys.exit(0 if visible and (rows[0] < 20 if sys.argv[1] == "top" else rows[-1] > h - 20) else 1)
' "$1"
}
wtype -k Up
wait_for selection_visible bottom
wtype -k Down
wait_for selection_visible top
wtype -M shift -k Tab -m shift
wait_for selection_visible bottom
wtype -k Tab
wait_for selection_visible top
wtype -k Escape
wait_for layers 'all(.[]; .namespace!="oniniri-popup")'
echo 'Window menu keeps keyboard selection visible on a short display'
"$app" ctl quit
wait_for layers 'length==0'
wait "$bar"
echo 'Graceful shutdown released the layer'
no_watcher
printf '[bar]\nright = ["tray","clock"]\n' >config/oniniri/config.toml
"$app" >tray.log 2>&1 &
bar=$!
wait_for layers 'any(.[]; .namespace=="oniniri-bar")'
has_watcher() {
    busctl --user get-property org.kde.StatusNotifierWatcher /StatusNotifierWatcher \
        org.kde.StatusNotifierWatcher IsStatusNotifierHostRegistered 2>/dev/null | grep -q 'b true'
}
wait_for has_watcher
printf '[bar]\nright = ["clock"]\n' >config/oniniri/config.toml
wait_for no_watcher
"$app" ctl quit
wait "$bar"
echo 'Private tray ownership released on config reload'
INNER
