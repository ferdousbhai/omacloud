#!/usr/bin/env bash
# The bar widget (contrib/omarchy-plugin) follows the line the daemon writes by the file's changes, with no timer
# that polls: it is linted, then run in a Quickshell of its own, with no display, on stand-ins for the two types it
# takes from the Omarchy shell (scripts/bar-widget/qs/Ui) and the one it reads its words through
# (scripts/bar-widget/qs/Commons), and handed lines as `omacloud watch` writes them
# (crates/omacloud/src/bar.rs). Each has to show within seconds, the first one too, written to a folder that was
# not there as the widget started; and a line left to go old has to read as a daemon gone, with nothing written.
# Without the `omacloud` command it says so, and a click opens the install page, a fixed address, with xdg-open (a
# stand-in).
#
#   scripts/bar-widget.sh
#
# Needs quickshell and qmllint (Arch: quickshell, qt6-declarative). The runtime directory is the test's own: the
# running shell and the real daemon's line are never read.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
plugin=$here/../contrib/omarchy-plugin
# Qt 6's, which Arch keeps out of PATH; a plain `qmllint` may be an older Qt's, with other options.
qmllint=/usr/lib/qt6/bin/qmllint
[ -x "$qmllint" ] || qmllint=qmllint6
for tool in qs "$qmllint" jq; do
  command -v "$tool" >/dev/null || { echo "bar-widget: $tool is required" >&2; exit 1; }
done

# Every warning is an error here: QML reports a property that does not exist only as the file loads.
"$qmllint" -W 0 -I "$here/bar-widget" "$plugin/Widget.qml"
jq -e '.entryPoints.barWidget == "Widget.qml"' "$plugin/manifest.json" >/dev/null
# Every catalog is a flat object of strings or CLDR plural maps (each with "other"), and English has the tooltip the widget asks for.
for catalog in "$plugin"/i18n/*.json; do
  jq -e '
    type == "object" and all(.[];
      type == "string" or (
        type == "object"
        and (.other | type == "string" and length > 0)
        and all(keys[]; IN("zero", "one", "two", "few", "many", "other"))
        and all(.[]; type == "string" and length > 0)
      )
    )
  ' "$catalog" >/dev/null \
    || { echo "bar-widget: $catalog is not a valid catalog" >&2; exit 1; }
done
jq -e '.tooltip | test("%1")' "$plugin/i18n/en.json" >/dev/null
# Omarchy's own check of the manifest, where there is an Omarchy.
if command -v omarchy-plugin-validate >/dev/null; then
  omarchy-plugin-validate "$plugin" >/dev/null
fi
# A timer that repeats is a poll.
if grep -n 'repeat: *true' "$plugin/Widget.qml"; then
  echo "bar-widget: the widget polls" >&2
  exit 1
fi

# Short: Quickshell puts a socket under the runtime directory, and a socket's path has little room.
work=$(mktemp -d /tmp/omacloud-bar.XXXXXX)
shell=
broadway=
cleanup() {
  [ -n "$shell" ] && kill "$shell" 2>/dev/null || true
  [ -n "$broadway" ] && kill "$broadway" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf "${work:?}"
}
trap cleanup EXIT
mkdir -p "$work/shell/Ui" "$work/shell/Commons" "$work/shell/i18n" "$work/run" "$work/home" "$work/sys" "$work/bin"
chmod 700 "$work/run"
cp "$plugin/Widget.qml" "$here/bar-widget/shell.qml" "$work/shell/"
cp "$plugin/i18n/"*.json "$work/shell/i18n/"
cp "$here/bar-widget/qs/Ui/"*.qml "$here/bar-widget/qs/Ui/qmldir" "$work/shell/Ui/"
cp "$here/bar-widget/qs/Commons/"*.qml "$here/bar-widget/qs/Commons/qmldir" "$work/shell/Commons/"
# The widget asks for `omacloud` by its name on the path: the path it runs with holds what it needs for that, an
# xdg-open that only writes down what it was asked to open (the real one is never on it) and, in bin, a stand-in
# omacloud while the test wants one installed.
for tool in sh mkdir; do ln -s "$(command -v "$tool")" "$work/sys/$tool"; done
printf '#!/bin/sh\n{ for a in "$@"; do printf "[%%s]" "$a"; done; echo; } >>"%s"\n' "$work/browsed" >"$work/sys/xdg-open"
printf '#!/bin/sh\necho "systemctl $*" >>"%s"\n' "$work/invoked" >"$work/sys/systemctl"
printf '#!/bin/sh\necho "omacloud $*" >>"%s"\n' "$work/invoked" >"$work/bin/omacloud"
chmod +x "$work/sys/xdg-open" "$work/sys/systemctl" "$work/bin/omacloud"
qs=$(command -v qs)

# A Quickshell built with GTK (Omarchy's, from 0.3.2.r7) exits where GTK finds no display, offscreen or not: it
# gets a broadway display of its own, which nothing shows. The display's socket is under this run's runtime
# directory, and so is the one its web page would be served on, in place of a port: two runs at once, as two
# checks on one computer are, would both want the same port, and the second's display would not start.
gdk=()
if command -v broadwayd >/dev/null; then
  XDG_RUNTIME_DIR="$work/run" broadwayd --unixsocket "$work/run/web" :47 >/dev/null 2>&1 &
  broadway=$!
  for _ in $(seq 30); do
    [ -S "$work/run/web" ] && break
    sleep 0.1
  done
  gdk=(GDK_BACKEND=broadway BROADWAY_DISPLAY=:47)
fi
# Starts the shell in $work/shell with a home of its own and only the stand-in programs, with what is given added to
# its environment.
start_shell() { # [NAME=value]...
  : >"$work/log"
  env -u WAYLAND_DISPLAY -u DISPLAY HOME="$work/home" XDG_RUNTIME_DIR="$work/run" XDG_CACHE_HOME="$work/home/cache" \
    XDG_CONFIG_HOME="$work/home/config" XDG_STATE_HOME="$work/home/state" XDG_DATA_HOME="$work/home/data" \
    PATH="$work/bin:$work/sys" "$@" \
    "${gdk[@]}" QT_QPA_PLATFORM=offscreen "$qs" --no-color -p "$work/shell" >>"$work/log" 2>&1 &
  shell=$!
}
start_shell

# The line as the daemon writes it: whole beside the file, then moved over it.
say() { # state text age-in-seconds
  mkdir -p "$work/run/omacloud"
  printf '{"state":"%s","text":"%s","at":%s}' "$1" "$2" $(($(date +%s) - ${3:-0})) >"$work/run/omacloud/bar.json.part"
  mv "$work/run/omacloud/bar.json.part" "$work/run/omacloud/bar.json"
}
# What the widget last said has to become `standing | tooltip` within the seconds given: far less than the half
# minute a poll took.
shows() { # seconds expected
  local last=
  for _ in $(seq $(($1 * 10))); do
    last=$(sed -n 's/.*standing: //p' "$work/log" | tail -n 1)
    [ "$last" = "$2" ] && return
    kill -0 "$shell" 2>/dev/null || break
    sleep 0.1
  done
  echo "bar-widget: expected '$2', the widget says '$last'" >&2
  cat "$work/log" >&2
  exit 1
}

# No daemon has written yet, and its folder is not there: the widget makes the folder to watch for the first line.
shows 10 'stopped | Omacloud: not running'
for _ in $(seq 100); do
  [ -d "$work/run/omacloud" ] && break
  sleep 0.1
done
[ -d "$work/run/omacloud" ] || { echo "bar-widget: the widget did not make the folder it watches" >&2; exit 1; }
# so that the watch is set before the first line, as it is long before a daemon's
sleep 0.5

say synced 'up to date'
shows 5 'synced | Omacloud: up to date'
say syncing syncing
shows 5 'syncing | Omacloud: syncing'
say paused 'paused on battery'
shows 5 'paused | Omacloud: paused on battery'
say attention 'stopped: open Omacloud to see why'
shows 5 'attention | Omacloud: stopped: open Omacloud to see why'

# A daemon that was killed: its last line is two seconds from old, and nothing more is written.
say synced 'up to date' 118
shows 5 'synced | Omacloud: up to date'
shows 6 'stopped | Omacloud: not running'
# One that comes back is believed at once,
say synced 'up to date'
shows 5 'synced | Omacloud: up to date'
# and one that stops says so itself.
say stopped 'not running'
shows 5 'stopped | Omacloud: not running'
# A line that is no JSON, or JSON null, reads as no daemon, not as the one before.
say synced 'up to date'
shows 5 'synced | Omacloud: up to date'
printf 'half a li' >"$work/run/omacloud/bar.json"
shows 5 'stopped | Omacloud: not running'
say synced 'up to date'
shows 5 'synced | Omacloud: up to date'
printf 'null' >"$work/run/omacloud/bar.json"
shows 5 'stopped | Omacloud: not running'

# A sticky stop alert stays shown even after oldAfter has passed, hides Sync Now & Pause,
# suppresses paced_until, ignores runSyncNow/togglePause, and refreshes relative timestamps on popup open.
popup_cmd() {
  printf '%s\n' "$1" >"$work/run/omacloud/test-popup.part"
  mv "$work/run/omacloud/test-popup.part" "$work/run/omacloud/test-popup"
}
popup_shows() { # seconds expected
  local last=
  for _ in $(seq $(($1 * 10))); do
    last=$(sed -n 's/.*popup: //p' "$work/log" | tail -n 1)
    [ "$last" = "$2" ] && return
    kill -0 "$shell" 2>/dev/null || break
    sleep 0.1
  done
  echo "bar-widget: expected popup '$2', got '$last'" >&2
  cat "$work/log" >&2
  exit 1
}
now=$(date +%s)
# Non-sticky pacing still displays paced_until in the popup subtitle.
printf '{"state":"synced","text":"up to date","at":%s,"paced_until":%s,"synced_at":%s}' \
  "$now" $((now + 600)) $((now - 10)) \
  >"$work/run/omacloud/bar.json.part"
mv "$work/run/omacloud/bar.json.part" "$work/run/omacloud/bar.json"
shows 5 'synced | Omacloud: up to date'
popup_cmd 1
popup_shows 5 'open=true sticky=false | detail=Changes queued · syncing in ~10 min | alerts= | actions=Sync Now,Pause,Open'
popup_cmd 0
popup_shows 5 'open=false sticky=false | detail=Changes queued · syncing in ~10 min | alerts= | actions='

now=$(date +%s)
printf '{"state":"attention","text":"stopped: open Omacloud to see why","at":%s,"sticky":true,"paced_until":%s,"synced_at":%s}' \
  $((now - 300)) $((now + 600)) $((now - 56)) \
  >"$work/run/omacloud/bar.json.part"
mv "$work/run/omacloud/bar.json.part" "$work/run/omacloud/bar.json"
shows 5 'attention | Omacloud: stopped: open Omacloud to see why'
popup_cmd 1
popup_shows 5 'open=true sticky=true | detail=Synced just now | alerts= | actions=Open'
popup_cmd sticky-call
for _ in $(seq 50); do
  grep -q 'sticky-call: done' "$work/log" && break
  sleep 0.1
done
grep -q 'sticky-call: done' "$work/log" || { echo "bar-widget: sticky-call did not complete" >&2; cat "$work/log" >&2; exit 1; }
sleep 0.2
[ ! -s "$work/invoked" ] || { echo "bar-widget: sticky stop invoked quick action: $(cat "$work/invoked")" >&2; exit 1; }
popup_cmd 0
popup_shows 5 'open=false sticky=true | detail=Synced just now | alerts= | actions='
sleep 5
popup_cmd 1
popup_shows 5 'open=true sticky=true | detail=Synced 1m ago | alerts= | actions=Open'
popup_cmd 0
popup_shows 5 'open=false sticky=true | detail=Synced 1m ago | alerts= | actions='

# Markup in a line is shown as text, never read as a tag by the bar's tooltip.
say attention '<img src=x>'
shows 5 'attention | Omacloud: ‹img src=x›'
# Rich popover fields (progress, singular/plural alerts, recent arrivals with markup-shaped filenames) load safely.
now=$(date +%s)
printf '{"state":"syncing","text":"syncing","at":%s,"progress":{"phase":"pushing","file":"Work/a.pdf","files_done":2,"files_total":5,"bytes_done":4000000,"bytes_total":10000000,"speed_bps":2000000},"requests":1,"conflicts":1,"noisy":1,"storage":{"used":420000000,"quota":1000000000,"plan":"free"},"recent":[{"path":"Docs/<script>.txt","folder":"/tmp/x","from":"pier","at":%s}]}' "$now" "$now" \
  >"$work/run/omacloud/bar.json.part"
mv "$work/run/omacloud/bar.json.part" "$work/run/omacloud/bar.json"
shows 5 'syncing | Omacloud: syncing'
popup_cmd 1
popup_shows 5 'open=true sticky=false | detail= | alerts=1 waiting for approval; 1 setting conflict to resolve; 1 file changing often | actions=Sync Now,Pause,Open'
printf '{"state":"syncing","text":"syncing","at":%s,"progress":{"phase":"pushing","file":"Work/a.pdf","files_done":2,"files_total":5,"bytes_done":4000000,"bytes_total":10000000,"speed_bps":2000000},"requests":1,"conflicts":2,"noisy":3,"storage":{"used":420000000,"quota":1000000000,"plan":"free"},"recent":[{"path":"Docs/<script>.txt","folder":"/tmp/x","from":"pier","at":%s}]}' "$now" "$now" \
  >"$work/run/omacloud/bar.json.part"
mv "$work/run/omacloud/bar.json.part" "$work/run/omacloud/bar.json"
popup_shows 5 'open=true sticky=false | detail= | alerts=1 waiting for approval; 2 setting conflicts to resolve; 3 files changing often | actions=Sync Now,Pause,Open'
for _ in $(seq 50); do
  grep -q 'details: Uploading Work/a.pdf \[2 / 5 files · 4 MB / 10 MB · 2 MB/s\] | req=1 conf=2 noisy=3 | rec=Docs/‹script›.txt' "$work/log" && break
  sleep 0.1
done
grep -q 'details: Uploading Work/a.pdf \[2 / 5 files · 4 MB / 10 MB · 2 MB/s\] | req=1 conf=2 noisy=3 | rec=Docs/‹script›.txt' "$work/log" \
  || { echo "bar-widget: popover details did not match:" >&2; cat "$work/log" >&2; exit 1; }
popup_cmd 0
# The words come from the catalog: a line it knows is shown as the catalog says, and its tooltip too, as the
# catalog changes.
jq '.["daemon.up to date"] = "in step" | .tooltip = "Omacloud says: %1"' "$plugin/i18n/en.json" \
  >"$work/shell/i18n/en.json.part"
mv "$work/shell/i18n/en.json.part" "$work/shell/i18n/en.json"
say synced 'up to date'
shows 5 'synced | Omacloud says: in step'

# Without `omacloud`, and no daemon: the widget says it isn't installed, and a click opens the install page and
# nothing else. A line from a daemon then is proof enough that it is installed.
kill "$shell"
wait "$shell" 2>/dev/null || true
cp "$plugin/i18n/en.json" "$work/shell/i18n/en.json"
rm -f "$work/bin/omacloud" "$work/run/omacloud/bar.json"
start_shell OMACLOUD_TEST_CLICK=1
shows 10 "stopped | Omacloud isn't installed: click for how to install it"
for _ in $(seq 100); do
  [ -s "$work/browsed" ] && break
  sleep 0.1
done
browsed=$(cat "$work/browsed" 2>/dev/null || true)
[ "$browsed" = "[https://github.com/ferdousbhai/omacloud#install]" ] \
  || { echo "bar-widget: xdg-open was asked to open '$browsed', expected the install page once" >&2; cat "$work/log" >&2; exit 1; }
say synced 'up to date'
shows 5 'synced | Omacloud: up to date'

echo "bar-widget: passed"
