#!/bin/bash
# Runs in the image of the Dockerfile next to it, which says how.
set -uo pipefail
case=${1:?x11-ibus, x11-fcitx5 or wayland-fcitx5}
export HOME=/tmp/home XDG_RUNTIME_DIR=/tmp/run LANG=C.UTF-8 GSETTINGS_BACKEND=keyfile
mkdir -p "$HOME/.config/fcitx5" "$XDG_RUNTIME_DIR" /tmp/w
chmod 700 "$XDG_RUNTIME_DIR"
cp /a.docx /tmp/w/a.docx

if [[ $case == x11-* ]]; then
    unset WAYLAND_DISPLAY
    export DISPLAY=:7
    Xvfb :7 -screen 0 1280x900x24 >/tmp/display.log 2>&1 &
    sleep 2
    openbox >/tmp/wm.log 2>&1 &
    key() { xdotool key --clearmodifiers "$1"; sleep .2; }
    ctrl() { key "ctrl+$1"; }
    click() { xdotool mousemove 640 260 click 1; }
else
    unset DISPLAY
    export WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1
    printf 'output HEADLESS-1 resolution 1280x900\nxwayland disable\n' >/tmp/sway.conf
    sway -c /tmp/sway.conf >/tmp/display.log 2>&1 &
    sleep 3
    WAYLAND_DISPLAY=$(basename "$(ls "$XDG_RUNTIME_DIR"/wayland-? | head -1)")
    SWAYSOCK=$(ls "$XDG_RUNTIME_DIR"/sway-ipc.* | head -1)
    export WAYLAND_DISPLAY SWAYSOCK
    key() { wtype -k "$1"; sleep .2; }
    ctrl() { wtype -M ctrl "$1" -m ctrl; sleep .2; }
    click() {
        for step in 'set 640 260' 'press button1' 'release button1'; do
            # shellcheck disable=SC2086
            swaymsg -q seat - cursor $step
        done
    }
fi
sleep 1

if [[ $case == *-ibus ]]; then
    export XMODIFIERS=@im=ibus
    gsettings set org.freedesktop.ibus.engine.hangul initial-input-mode hangul
    ibus-daemon --xim --daemonize --replace --panel disable
    sleep 3
    ibus engine hangul
else
    export XMODIFIERS=@im=fcitx
    cat >"$HOME/.config/fcitx5/profile" <<'E'
[Groups/0]
Name=Default
Default Layout=us
DefaultIM=hangul

[Groups/0/Items/0]
Name=keyboard-us
Layout=

[Groups/0/Items/1]
Name=hangul
Layout=

[GroupOrder]
0=Default
E
    fcitx5 >/tmp/im.log 2>&1 &
    sleep 4
fi

/app /tmp/w/a.docx >/tmp/app.log 2>&1 &
sleep 10
click
sleep 1
ctrl a
key Left
sleep .5
if [[ $case == *-fcitx5 ]]; then
    # Only a focused window has an input method to switch.
    fcitx5-remote -o
    sleep .5
fi

failed=0
# Saves a copy and compares what its first paragraph has before "1. ".
expect() {
    ctrl s
    sleep 1.5
    local found
    found=$(python3 - <<'P'
import re, zipfile
xml = zipfile.ZipFile('/tmp/w/a.edited.docx').read('word/document.xml').decode()
first = re.search(r'<w:p[ >].*?</w:p>', xml, re.S)[0]
print(''.join(re.findall(r'<w:t(?: [^>]*)?>([^<]*)', first)).split('1. ')[0] + '|')
P
    )
    if [[ $found == "$2|" ]]; then
        echo "ok: $1"
    else
        echo "FAILED: $1: expected '$2|', found '$found'"
        failed=1
    fi
}

for k in g k s r m f space; do key $k; done
expect 'composed text is committed' '한글 '
for k in d k s BackSpace; do key $k; done
expect 'backspace takes back one letter of a composition' '한글 아'
ctrl z
expect 'a composition is one undo step' '한글 '
ctrl z
expect 'a typed word is one undo step' ''
[[ $failed == 0 ]] || cat /tmp/app.log
exit $failed
