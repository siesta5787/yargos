#!/bin/bash
# QEMU test of SYSTEM > Display on the real dashboard, driven with key presses: a new resolution is only tried (nothing saved)
# and goes back by itself after the wait; Keep saves it (SCREEN_MODE= in /data/yargos.conf) and it stays; a refresh rate is
# saved with it; YARG is started at that size (run-yarg passes -screen-width/-height to a stand-in YARG); the choice survives
# a restart; Automatic removes it again. QEMU's virtual screen prefers 1280x800 and offers sizes up to 5120x2160.
# Needs the normal image (tools/br.sh). About 5 minutes.
#
#   tools/test-display.sh
set -u
HERE=$(cd "$(dirname "$0")/.." && pwd)
BUILD=${YARGOS_BUILD_DIR:-$HOME/yargos-build}
Q=$BUILD/qemu
W=$BUILD/display-test
mkdir -p "$W/shots"
fail=0
ok()  { echo "  ok   $*"; }
bad() { echo "  FAIL $*"; fail=1; }
eq() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (expected '$2', got '$3')"; fi; }
has() { case $3 in *"$2"*) ok "$1" ;; *) bad "$1 (wanted '$2' in: $3)" ;; esac; }
qstop() { kill $(ps -eo pid,args | awk '/qemu-system/ && !/awk/ {print $1}') 2>/dev/null; sleep 2; }
g() {
    local out
    out=$("$HERE/tools/qemu-sh.sh" "echo @@B; $*; echo @@E" 2>/dev/null | tr -d '\r')
    [ "$(grep -c '@@E$' <<< "$out")" -ge 1 ] || return 1
    sed -n '/@@B$/,/@@E$/p' <<< "$out" | sed '1d;$d'
}
until_g() { local end=$((SECONDS + ${2:-120})); while [ $SECONDS -lt $end ]; do g "$1" >/dev/null 2>&1 && return 0; sleep 2; done; return 1; }
k() { "$HERE/tools/qemu-key.sh" "$@"; }
# A screenshot; prints the guest's screen size (the dashboard's window follows it).
shot() { "$HERE/tools/qemu-shot.sh" "$W/shots/$1.png" 2>/dev/null | sed -n 's/.*(\([0-9]*x[0-9]*\)).*/\1/p'; }
saved() { g 'grep ^SCREEN_MODE= /data/yargos.conf || echo none'; }
# Press DOWN n times.
downs() { local i; for i in $(seq 1 "$1"); do k down; done; }

echo "== starting the guest"
qstop
rm -f "$Q/overlay.qcow2" "$Q/OVMF_VARS.fd"
qemu-img create -q -f qcow2 -b "$BUILD/output/images/yargos.img" -F raw "$Q/overlay.qcow2" 64G
(cd "$HERE" && CMDLINE="loglevel=4" HEADLESS=1 tools/qemu-run.sh >"$W/qemu.log" 2>&1 &)
until_g 'mountpoint -q /data && pidof yargos-home >/dev/null' 240 || { bad "the guest did not come up"; exit 1; }
sleep 8
# No automatic YARG update: 3 minutes after boot it would replace the stand-in below with the real YARG from GitHub.
g 'systemctl stop yargos-update.timer; echo AUTO_UPDATE=no >> /data/yargos.conf' >/dev/null
# A stand-in YARG that records how run-yarg started it (the real one is not in the clean image).
g "mkdir -p /data/apps/yarg/0.0.1 && printf '%s\\n' '#"'!'"/bin/sh' 'echo \"\$*\" > /tmp/yarg-args' > /data/apps/yarg/0.0.1/YARG && chmod +x /data/apps/yarg/0.0.1/YARG && ln -sfn 0.0.1 /data/apps/yarg/current && chown -R player:player /data/apps/yarg/0.0.1" >/dev/null
report=$(g 'DISPLAY=:0 yargos-home screens')
echo "$report" | sed 's/^/       /'
eq "the screen starts at its preferred mode" 1280x800 "$(shot start)"
eq "nothing is chosen yet" none "$(saved)"
# The row of 1920x1080 in the resolution list: Automatic, then each size once, biggest first (as `choices` prints them).
row=$(echo "$report" | sed -n 's/^choices: //p' | tr ' ' '\n' | sed 's/@.*//' | awk '!seen[$0]++' | grep -n -x 1920x1080 | cut -d: -f1)
[ -n "$row" ] || { bad "1920x1080 is not among the choices"; qstop; exit 1; }

echo "== SYSTEM > Display > Resolution > 1920 x 1080, not kept"
k down down down down ret; sleep 2; downs 4; k ret; sleep 3      # SYSTEM, then Display (its 5th row)
shot display >/dev/null
k ret; sleep 2; shot sizes >/dev/null
downs "$row"; k ret; sleep 5
eq "the new mode is shown at once" 1920x1080 "$(shot trying)"
eq "but nothing is saved while it is on trial" none "$(saved)"
sleep 20
eq "unanswered, the earlier mode comes back by itself" 1280x800 "$(shot undone)"
eq "and still nothing is saved" none "$(saved)"

echo "== the same, kept"
k ret; sleep 2; downs "$row"; k ret; sleep 5
k right ret; sleep 3
eq "Keep saves it" "SCREEN_MODE=1920x1080" "$(saved)"
sleep 22
eq "and it stays after the wait" 1920x1080 "$(shot kept)"
has "the launcher reports the choice" "chosen (SYSTEM > Display): 1920x1080" "$(g 'DISPLAY=:0 yargos-home screens')"

echo "== Refresh rate > 50 Hz"
k down ret; sleep 2; shot rates >/dev/null
k down down ret; sleep 5; k right ret; sleep 3                   # Automatic, 60 Hz, 50 Hz
eq "the rate is saved with the size" "SCREEN_MODE=1920x1080@50" "$(saved)"
eq "the size is unchanged" 1920x1080 "$(shot rate-kept)"
shot display-after >/dev/null

echo "== YARG starts at that size"
k esc; sleep 2; k esc; sleep 10; k up up up up; sleep 1         # back to the main menu (it reads YARG's status again)
shot home >/dev/null
k ret
until_g '[ -s /tmp/yarg-args ]' 60      # (the dashboard first waits up to 15 s for Bluetooth to be quiet)
has "run-yarg gave YARG the screen's size" "-screen-width 1920 -screen-height 1080" "$(g 'cat /tmp/yarg-args 2>/dev/null')"

echo "== the choice survives a restart"
g 'reboot' >/dev/null 2>&1; sleep 15
until_g 'mountpoint -q /data && pidof yargos-home >/dev/null' 240 || { bad "the guest did not come back"; qstop; exit 1; }
g 'systemctl stop yargos-update.timer' >/dev/null
sleep 8
eq "the dashboard comes up at the chosen size" 1920x1080 "$(shot after-restart)"

echo "== Automatic again"
k down down down down ret; sleep 2; downs 4; k ret; sleep 3; k ret; sleep 2
for i in $(seq 1 "$row"); do k up; done                         # (the list opens on the size in use; UP wraps, so count)
k ret; sleep 5; k right ret; sleep 3
eq "Automatic removes the choice" none "$(saved)"
eq "and the screen is back at its preferred mode" 1280x800 "$(shot automatic)"

qstop
echo "screenshots: $W/shots"
[ $fail = 0 ] && echo "ALL PASSED" || echo "SOME CHECKS FAILED"
exit $fail
