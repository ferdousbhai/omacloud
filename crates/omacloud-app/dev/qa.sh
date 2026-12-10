#!/usr/bin/env bash
set -Eeuo pipefail

# The app's scripted QA (omui's feature `qa`) on dev/fake-omacloud's made-up account, by omui's own runner: dev/qa.sh
# of the omui Cargo.lock pins (omui's README, "Scripted QA"). That runner gives the app a broadway display of its own,
# a private HOME and XDG directories and no session bus, so no window opens anywhere and nothing of the desktop it is
# run from is read. This one adds only what is Omacloud's: the CLI and the other programs the app runs are stand-ins,
# so no real account or storage is reached.
#
#   dev/qa.sh <app built with --features qa> <script.jsonl> [directory for the shots]
#
# A script's `# state: new|gone|error|account` line is what the made-up `omacloud status` answers as the app starts
# (default: account). The file chooser and the language are omui's QA commands (`picker`, `language`); a `language`
# command's `catalog` is read beside the script, as in omui's own scripts. Shots are written relative to the directory
# given (default: a scratch one, removed after), which also gets calls.log, every program the app ran, in order.
(( $# == 2 || $# == 3 )) || { echo "usage: $0 <app> <script.jsonl> [directory]" >&2; exit 2; }
app=$(realpath -- "$1")
script=$(realpath -- "$2")
here=$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)

# Offline, cargo has only the crates a build here downloaded, so the metadata is of this computer's platform alone: a
# fresh cargo home has none of another's (Android's, Windows'). Callers running many scripts can pass OMUI_QA directly.
if [[ -n ${OMUI_QA:-} ]]; then
  omui_qa=$OMUI_QA
else
  cargo_path=$HOME/.cargo/bin:$PATH
  host=$(PATH=$cargo_path rustc -vV | sed -n 's/^host: //p')
  omui=$(PATH=$cargo_path cargo metadata --locked --offline --format-version 1 --filter-platform "$host" \
    --manifest-path "$here/../Cargo.toml" | jq -r '.packages[] | select(.name == "omui") | .manifest_path')
  omui_qa=$(dirname -- "$omui")/dev/qa.sh
fi
[[ -x $omui_qa ]] || { echo "qa: no dev/qa.sh at $omui_qa" >&2; exit 1; }

# The runner's root (OMUI_QA_ROOT), which it leaves for this script to remove: the app's home and XDG directories, and
# beside them the stand-ins and what the made-up CLI answers.
root=$(mktemp -d /tmp/omacloud-qa.XXXXXX)
trap 'rm -rf -- "${root:?}"' EXIT
out=${3:-$root/shots}
mkdir -p "$root/fake" "$out"
out=$(realpath -- "$out")

state=$(sed -n 's/^# state: *//p' "$script" | head -n 1)
printf '%s\n' "${state:-account}" > "$root/fake/state"
: > "$root/fake/calls.log"
"$here/stand-ins" "$root/bin" "$root/fake/calls.log"

run_script=$script
if (( $# == 2 )); then
  # Shots go to a scratch directory that is removed on exit; skip redundant PNG renders
  # while keeping one shot in account.jsonl so screenshot capture stays smoke-tested.
  mkdir -p "$root/qa"
  for sibling in "$(dirname -- "$script")"/*.json; do
    [[ -e $sibling ]] && ln -s "$sibling" "$root/qa/$(basename -- "$sibling")"
  done
  run_script=$root/qa/$(basename -- "$script")
  if [[ $(basename -- "$script") == account.jsonl ]]; then
    awk '/^\{"do":"shot",/ { if (++n > 1) next } { print }' "$script" > "$run_script"
  else
    grep -v '^{"do":"shot",' "$script" > "$run_script"
  fi
fi

status=0
(
  # The app runs in the directory of the shots, where a shot's path is written.
  cd "$out"
  # The config named does not exist: the made-up CLI never reads it, and the real one would find no account.
  PATH=$root/bin:/usr/bin OMACLOUD_BIN=$here/fake-omacloud OMACLOUD_CONFIG=$root/config.toml \
    OMACLOUD_FAKE_STATE=$root/fake OMACLOUD_FAKE_INIT_DELAY=${OMACLOUD_FAKE_INIT_DELAY:-0.5} \
    OMUI_QA_ROOT=$root "$omui_qa" "$app" "$run_script"
) || status=$?
cp -- "$root/fake/calls.log" "$out/calls.log"
(( status == 0 )) || { echo "qa: programs the app ran:" >&2; sed 's/^/  /' "$root/fake/calls.log" >&2; }
exit "$status"
