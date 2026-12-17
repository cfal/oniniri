#!/usr/bin/env bash
# Isolated native Sway session with private home, sockets and bus.
app=$(realpath "${1:-target/debug/oniniri}")
test -x "$app" || exit 1
for cmd in sway swaymsg kitty grim jq wtype dbus-run-session python3; do
    command -v "$cmd" >/dev/null || { echo "Missing test dependency $cmd" >&2; exit 1; }
done
set -euo pipefail
test_dir="$(mktemp -d)"
trap 'rm -rf "$test_dir"' EXIT
export layouts=${2:-}
if [[ $layouts == --layouts ]]; then
    cp "$(dirname "$0")/../examples/sway-bindings.conf" "$test_dir/bindings.conf"
fi
cd "$test_dir"
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET NIRI_SOCKET SWAYSOCK I3SOCK DBUS_SESSION_BUS_ADDRESS
export XDG_RUNTIME_DIR=$PWD HOME=$PWD/home XDG_CONFIG_HOME=$PWD/config
export XDG_CACHE_HOME=$PWD/cache XDG_DATA_HOME=$PWD/data XDG_STATE_HOME=$PWD/state
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=$PWD/missing PULSE_SERVER=unix:$PWD/no-pulse
export WLR_BACKENDS=headless WLR_HEADLESS_OUTPUTS=1 WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1
export LIBGL_ALWAYS_SOFTWARE=1 XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=sway
mkdir -p "$HOME" config/oniniri
cat >private.conf <<'EOF'
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <policy context="default">
    <allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/>
  </policy>
</busconfig>
EOF
timeout 80 dbus-run-session --config-file="$PWD/private.conf" -- bash -seu -o pipefail -- "$app" <<'INNER'
app=$1
trap 'jobs -pr | xargs -r kill 2>/dev/null || true; wait || true' EXIT
trap 'echo "Failed at line $LINENO: $BASH_COMMAND"; tail -n 8 app.log sway.log 2>/dev/null || true' ERR
wait_for() {
    for _ in {1..100}; do
        if "$@"; then return 0; fi
        sleep .05
    done
    echo "Timed out waiting for $*" >&2
    return 1
}
printf 'output * mode 1440x900\nfocus_follows_mouse no\ndefault_border pixel 0\n' >sway.conf
printf 'bindsym Mod4+w layout tabbed\nbindsym Mod4+e layout toggle split\n' >>sway.conf
if [[ $layouts == --layouts ]]; then
    mkdir -p "$HOME/.local/bin"
    ln -s "$app" "$HOME/.local/bin/oniniri"
    cat bindings.conf >>sway.conf
fi
sway -c "$PWD/sway.conf" >sway.log 2>&1 &
pid=$!
export WAYLAND_DISPLAY=wayland-1 SWAYSOCK=$PWD/sway-ipc.$UID.$pid.sock
wait_for test -S "$SWAYSOCK"
wait_for test -S "$WAYLAND_DISPLAY"
# Keep a pointer attached to seat0. The headless backend has no devices,
# so a Wayland client otherwise starts without wl_pointer capabilities.
python3 - <<'PY' &
import os, socket, struct
s = socket.socket(socket.AF_UNIX)
s.connect(os.path.join(os.environ['XDG_RUNTIME_DIR'], os.environ['WAYLAND_DISPLAY']))
def send(obj, op, data):
    s.sendall(struct.pack('=II', obj, (len(data)+8)<<16 | op) + data)
send(1, 1, struct.pack('=I', 2))  # wl_display.get_registry
while True:
    header = s.recv(8, socket.MSG_WAITALL)
    if not header:
        break
    obj, code = struct.unpack('=II', header)
    data = s.recv((code>>16)-8, socket.MSG_WAITALL)
    if obj == 2 and code & 0xffff == 0:
        name, n = struct.unpack_from('=II',data)
        if data[8:8+n-1] == b'zwlr_virtual_pointer_manager_v1':
            send(2, 0, data[:8+((n+3)//4)*4] + struct.pack('=II', 1, 3))
            send(3, 0, struct.pack('=II', 0, 4))  # create_virtual_pointer
PY
has_pointer() { swaymsg -rt get_seats | jq -e 'any(.[]; .capabilities % 2 == 1)' >/dev/null; }
wait_for has_pointer
wtype -s 80000 &
has_keyboard() { swaymsg -rt get_seats | jq -e 'any(.[]; .capabilities >= 3)' >/dev/null; }
wait_for has_keyboard
tree() { swaymsg -rt get_tree | jq -e "$1" >/dev/null; }
open() {
    local palette=()
    if [[ $layouts == --layouts ]]; then
        case "$1" in
            A) palette=(-o "background=#1f6846");;
            B) palette=(-o "background=#8c2246");;
            C) palette=(-o "background=#22589e");;
        esac
    fi
    kitty --config NONE "${palette[@]}" --class "$1" --title "$1" -o linux_display_server=wayland -o confirm_os_window_close=0 sleep 90 >"$1.log" 2>&1 &
    wait_for tree "any(..|objects;.app_id?==\"$1\" and .focused)"
}
winid() { swaymsg -rt get_tree|jq -r --arg a "$1" '..|objects|select(.app_id?==$a)|.id'; }
printf '[bar]\nright = []\n' >config/oniniri/config.toml
mkdir -p bin
printf '#!/bin/sh\necho opened >> "$HOME/blueman-launched"\n' >bin/blueman-manager
chmod +x bin/blueman-manager
# Refuse a noexec test directory before relying on PATH to shadow the real app.
"$PWD/bin/blueman-manager"
test "$(cat "$HOME/blueman-launched")" = opened
unlink "$HOME/blueman-launched"
export PATH="$PWD/bin:$PATH"
focus() { tree "any(..|objects; .id?==$1 and .focused)"; }
click() {
    local button=button1
    case ${2:-left} in right) button=button3;; middle) button=button2;; esac
    # Model pointer motion into a menu. A single warp during a layer resize
    # can leave the pointer on the underlying client until its next motion.
    swaymsg -q "seat seat0 cursor set $(($1 - 1)) ${3:-14}"
    sleep .1
    swaymsg -q "seat seat0 cursor set $1 ${3:-14}"
    sleep .1
    swaymsg -q "seat seat0 cursor press $button"
    sleep .04
    swaymsg -q "seat seat0 cursor release $button"
}
# Wait for the popup background before moving onto a newly mapped layer.
# The input region can lag its creation when the software renderer is busy.
popup_painted() {
    grim -s 1 -g "$1,$2 2x2" -t ppm - | python3 -c '
import sys
parts = sys.stdin.buffer.read().split(b"\n", 3)
if len(parts) != 4 or parts[:3] != [b"P6", b"2 2", b"255"] or len(parts[3]) != 12:
    sys.exit(1)
r, g, b = parts[3][:3]
sys.exit(("present" if r < g < b else "absent") != sys.argv[1])
' "${3:-present}"
}
# The amber focus line must move to the correct third of the bar.
active() {
    grim -s 1 -g '0,0 1440x2' -t ppm - | python3 -c '
import sys
s = sys.stdin.buffer
assert s.readline().strip() == b"P6"
assert s.readline().split() == [b"1440", b"2"] and s.readline().strip()==b"255"
pixels=s.read()
lit = [x for x in (240,720,1200) if all(abs(a-b)<12 for a,b in zip(pixels[3*x:3*x+3], (246,200,95)))]
sys.exit(lit != [int(sys.argv[1])])
' "$1"
}
if [[ $layouts == --layouts ]]; then
    cat >>config/oniniri/config.toml <<'CFG'
[sway]
layout_mode = "solo"
reserved_workspaces = [2]
[sway.launchers]
terminal = ["kitty","--config","NONE","--class","E","--title","E","-o","linux_display_server=wayland","-o","confirm_os_window_close=0","sleep","60"]
CFG
    # Adopt an existing layout, then let new windows start alone.
    open A
    open B
    a=$(winid A); b=$(winid B)
    swaymsg -q "[con_id=$a] resize set width 576 px"
    "$app" --no-tray >app.log 2>&1 &
    bar=$!
    pair() {
        tree "any(..|objects; .id?==$a and .rect.width==576 and .rect.height==870) and
              any(..|objects; .id?==$b and .rect.x==576 and .rect.width==864 and .rect.height==870)"
    }
    wait_for pair
    open C
    c=$(winid C)
    wait_for tree "any(..|objects; .name?==\"3\" and .nodes[0].id==$c and .nodes[0].rect.width==1440 and .nodes[0].rect.height==870)"
    wait_for active 1200
    wait_for pair
    echo 'Startup adopted a 40/60 pair and solo placement skipped reserved workspace 2'

    # C stays visible. From left to right expect C, selected B and A.
    # The two hidden terminals have different background colors.
    picker_visible() {
        grim -s 1 -g '0,400 1440x1' -t ppm - | python3 -c '
import sys
parts = sys.stdin.buffer.read().split(b"\n", 3)
assert parts[:3] == [b"P6", b"1440 1", b"255"] and len(parts[3]) == 4320
colors = {304:(34,88,158), 518:(246,200,95), 720:(140,34,70), 1136:(31,104,70)}
sys.exit(not all(all(abs(a-b)<8 for a,b in zip(parts[3][3*x:3*x+3], rgb))
                 for x, rgb in colors.items()))'
    }
    wtype -M alt -k Tab -s 1800 -m alt &
    chord=$!
    wait_for picker_visible
    tree "any(..|objects; .id?==$c and .visible)"
    wait "$chord"
    wait_for focus "$b"
    wait_for pair
    wtype -M alt -k Tab -s 250 -k Escape -m alt
    sleep .3
    focus "$b"
    wtype -M alt -k Tab -m alt
    wait_for focus "$c"
    wtype -M alt -M shift -k Tab -s 350 -m shift -m alt
    wait_for focus "$a"
    wait_for active 240
    # The frozen order is A, C, B. Advancing twice must skip C without
    # visiting its workspace and leave A as the previous selection.
    wtype -M alt -k Tab -s 350 -k Tab -s 250 -m alt
    wait_for focus "$b"
    wtype -M alt -k Tab -m alt
    wait_for focus "$a"
    wait_for active 240
    echo 'Held, cancelled, quick and reverse Alt+Tab selected by window history'

    click 240
    click 240
    wait_for pair
    tree "any(..|objects; .id?==$a and .focused and .fullscreen_mode==0)"
    click 720
    wait_for focus "$b"
    click 1428 right
    wait_for tree "any(..|objects; .id?==$a and .rect.width==576) and
                   any(..|objects; .id?==$b and .focused and .rect.height==435) and
                   any(..|objects; .id?==$c and .visible and .rect.x==576 and .rect.y==465)"
    echo 'Repeated focused clicks preserved size and joining the hidden task split only B'

    # Separate follows both split actions and precedes Close.
    click 1200 right
    wait_for popup_painted 1230 288
    click 1260 left 286
    wait_for tree "any(..|objects; .id?==$c and .focused and .rect.width==1440)"
    wait_for pair
    click 720
    wait_for focus "$b"
    wtype -M logo -M ctrl -k Return -m ctrl -m logo
    wait_for tree 'any(..|objects; .app_id?=="E" and .rect.height==435 and .rect.y==465)'
    e=$(winid E)
    click 1250
    wait_for focus "$c"
    click 855
    wait_for focus "$e"
    tree "any(..|objects; .id?==$a and .visible and .rect.width==576) and
          any(..|objects; .id?==$b and .visible and .rect.height==435) and
          any(..|objects; .id?==$e and .visible and .rect.y==465)"
    echo 'Separate, anchored terminal launch and nested layout recall worked through real inputs'

    # A context menu on an unfocused output must create its solo workspace
    # there, without evicting the visible window on the second monitor.
    swaymsg -q create_output
    wait_for tree 'any(..|objects; .name?=="HEADLESS-2")'
    swaymsg -q 'focus output HEADLESS-2'
    open F
    f=$(winid F)
    wait_for tree "any(..|objects; .id?==$f and .rect.y==30 and .rect.x==1440)"
    click 855 right
    wait_for popup_painted 890 221
    click 916 left 221
    wait_for tree "any(..|objects; .id?==$e and .focused and .rect.x==0 and .rect.width==1440) and
                   any(..|objects; .id?==$f and .visible and .rect.x==1440)"
    wtype -M alt -k Tab -m alt
    wait_for focus "$f"
    tree "any(..|objects; .id?==$e and .visible and .rect.x==0)"
    echo 'A secondary bar kept its layout on that output and Alt+Tab crossed displays'

    # The new bar height acknowledges the config reload. Remove the reservation
    # so it cannot mask accidental automatic placement on workspace 2.
    sed -i -e '/^right =/a height = 32' -e '/^reserved_workspaces/d' \
        -e 's/"solo"/"manual"/' -e 's/"E"/"H"/g' config/oniniri/config.toml
    wait_for tree "any(..|objects; .id?==$f and .rect.y==32)"
    open G
    g=$(winid G)
    swaymsg -q 'layout tabbed'
    "$app" ctl open alone
    wait_for tree 'any(..|objects; .app_id?=="H" and .focused and .rect.width==1440 and .rect.height==868)'
    tree "any(..|objects; .layout?==\"tabbed\" and ([.nodes[].id]|sort)==[$f,$g])"
    echo 'Manual placement preserved native tabs and an explicit solo launch filled the area below the bar'
    "$app" ctl quit
    wait "$bar"
    exit 0
fi
"$app" --no-tray >app.log 2>&1 &
bar=$!
open A
open B
open C
a=$(winid A); b=$(winid B); c=$(winid C)
wait_for tree 'any(..|objects; .app_id?=="C" and .rect.y==30 and .rect.height==870)'
wait_for active 1200
click 240
wait_for focus "$a"
wait_for active 240
echo 'Bar reserves space at the top and buttons focus real Sway containers'
click 720 right
wait_for popup_painted 760 58
click 810 left 54
wait_for focus "$b"
wait_for active 720
click 240
wait_for focus "$a"
# A | B, followed by A | (B / C).
click 948
wait_for tree "any(..|objects; .id?==$a and .rect.width==360) and any(..|objects; .id?==$b and .rect.x==360)"
wait_for focus "$a"
click 720
wait_for focus "$b"
click 1428 right
wait_for tree "any(..|objects; .id?==$a and .rect.x==0 and .rect.width==720) and any(..|objects; .id?==$b and .rect.x==720 and .rect.y==30 and .rect.height==435) and any(..|objects; .id?==$c and .rect.x==720 and .rect.y==465 and .rect.height==435)"
wait_for focus "$b"
tree 'all(..|objects; (.marks? // []) == [])'
echo 'Sway split gestures preserved both sides and the original focus'
click 1200 middle
wait_for tree "all(..|objects; .id? != $c) and any(..|objects; .id?==$b and .rect.height==870)"
echo 'Closing the lower task let Sway fill the right side'
swaymsg -q 'workspace 2'
open D
sleep .25
click 1404
wait_for popup_painted 1100 146
click 1150 left 146
wait_for focus "$b"
echo 'Workspace chooser returned to the active leaf on workspace 1'
# Dismiss a context menu before clicking on any of its rows.
sleep .25
click 240 right
wait_for popup_painted 270 95
click 990 left 350
wait_for popup_painted 270 95 absent
wait_for focus "$b"
# Viewport-relative width controls operate on the selected task and stay open.
sleep .25
click 240 right
wait_for popup_painted 270 95
click 445 left 91
wait_for tree "any(..|objects; .id?==$a and .rect.width==792)"
click 369 left 91
wait_for tree "any(..|objects; .id?==$a and .rect.width==720)"
click 240 left 350
echo 'Window menu resized a tile in both directions'
wait_for focus "$a"
cycle_to() {
    "$app" ctl cycle-width
    wait_for tree "any(..|objects; .id?==$a and .focused and .rect.width==$1 and .fullscreen_mode==$2)"
}
cycle_to 480 0
cycle_to 1440 1
cycle_to 720 0
echo 'Half, third, fullscreen and back to half'
# Sway does not always publish a window event for focus parent.
swaymsg -q 'focus parent'
wait_for tree 'any(..|objects; .type?=="con" and .focused and (.nodes|length)>1)'
click 240
wait_for focus "$a"
tree "any(..|objects; .id?==$a and .rect.width==720)"
echo 'Clicking a child of a focused parent selected it without cycling'
# Hotplug, then leave an inactive connector in the output list.
swaymsg -q create_output
wait_for tree 'any(..|objects; .name?=="HEADLESS-2")'
swaymsg -q 'output HEADLESS-1 position 0 0; output HEADLESS-2 mode 1180x710 position 1440 0; focus output HEADLESS-2'
open E
wait_for tree 'any(..|objects; .app_id?=="E" and .rect.y==30 and .rect.x==1440)'
sleep .3
click 240
wait_for focus "$a"
click 1800
wait_for focus "$(winid E)"
swaymsg -q 'output HEADLESS-2 disable'
swaymsg -q "[con_id=$b] focus"
sleep .3
click 240
wait_for focus "$a"
echo 'Buttons remained usable across output addition and removal'
swaymsg -q 'workspace 44'
open G
swaymsg -q 'splitv'
open H
h=$(winid H)
wait_for tree "any(..|objects; .id?==$h and .rect.width==1440 and .rect.height==435)"
sleep .3
swaymsg -q 'focus parent'
wait_for tree 'any(..|objects; .focused? and .layout?=="splitv")'
click 1050
wait_for focus "$h"
tree "any(..|objects; .id?==$h and .rect.width==1440 and .rect.height==435)"
echo 'A vertical-only split restores focus without a width change'
# A fractional-scale output must have a clickable module at the far right.
# Navigate to a taller panel and back. Sway revokes keyboard focus on a
# layer-shell resize, which used to dismiss the popup on the first click.
swaymsg -q 'output HEADLESS-1 mode 2880x1800 scale 1.6'
wait_for tree "any(..|objects; .id?==$h and .rect.width==1800)"
printf '[bar]\nright = ["bluetooth"]\n' >config/oniniri/config.toml
sleep .6
# The first click outside must dismiss even when the underlying tile
# already had focus. No click inside the panel should be necessary.
click 1784 right
wait_for popup_painted 1420 270
click 1000 left 1000
wait_for popup_painted 1420 58 absent
wait_for focus "$h"
sleep .25
click 1784 right
wait_for popup_painted 1420 270
swaymsg -q 'seat seat0 cursor set 1500 65'
sleep .15
click 1100 left 250
wait_for popup_painted 1420 58 absent
wait_for focus "$(winid G)"
# The bar shares the client with the popup. Opening a different panel
# must keep the new one alive, and selecting a task must dismiss it.
sleep .25
click 1784 right
wait_for popup_painted 1420 270
click 1784
wait_for popup_painted 1420 270 absent
wait_for popup_painted 1420 58
click 1100
wait_for popup_painted 1420 58 absent
wait_for focus "$h"
echo 'Outside clicks dismissed context menus and Quick Settings without swallowing the click'
sleep .25
click 1784
wait_for popup_painted 1420 58
click 1732 left 65  # Quick Settings
wait_for popup_painted 1420 270
click 1510 left 190 # Bluetooth
panel_shrunk() { popup_painted 1420 58 && popup_painted 1420 270 absent; }
wait_for panel_shrunk
click 1690 left 116
wait_for test -s "$HOME/blueman-launched"
test "$(cat "$HOME/blueman-launched")" = opened
# The former lower half of Quick Settings must pass clicks to the top tile.
click 1590 left 300
wait_for popup_painted 1420 58 absent
wait_for focus "$(winid G)"
echo 'Fractional bar, popup navigation and click-through after shrinking passed'
# Start again and use Escape immediately after growing the panel. A pointer
# click inside the larger panel could otherwise hide a loss of keyboard focus.
click 1784
wait_for popup_painted 1420 58
click 1732 left 65
wait_for popup_painted 1420 270
wtype -k Escape
popup_gone() { popup_painted 1420 58 absent && popup_painted 1420 270 absent; }
wait_for popup_gone
echo 'Quick Settings retained keyboard focus after growing'
# Two tasks on this workspace. Badges share a background distinct from
# the title text and icon. Sample both starts, allowing for the chooser.
group_badges() {
    grim -s 1 -g '0,0 1800x30' -t ppm - | python3 -c '
import sys
s = sys.stdin.buffer
assert s.readline().strip() == b"P6"
assert s.readline().split() == [b"1800", b"30"] and s.readline().strip() == b"255"
pixels = s.read()
assert len(pixels) == 1800*30*3
for left, right in [(27,42), (840,940)]:
    count = sum(all(abs(a-b)<8 for a,b in zip(pixels[i:i+3],(56,72,91)))
                for y in range(8,22) for x in range(left,right) for i in [3*(1800*y+x)])
    if (count >= 60) != (sys.argv[1] == "shown"):
        sys.exit(1)
' "$1"
}
wait_for group_badges hidden
wtype -M logo -k w -m logo
wait_for group_badges shown
click 1100
wait_for focus "$h"
wait_for group_badges shown
wtype -M logo -k e -m logo
wait_for group_badges hidden
echo 'Group numbers appeared on both tabs, survived focus and cleared on split'
"$app" ctl quit
wait "$bar"
wait_for tree "any(..|objects; .id?==$a and .rect.y==0)"
echo 'Shutdown released the reserved area'
INNER
