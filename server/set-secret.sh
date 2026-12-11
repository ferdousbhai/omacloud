#!/usr/bin/env bash
# Set one of the Worker's secrets (README.md lists them) without it going
# into the shell's history or on screen: asked for with no echo, or read from
# stdin when that isn't a terminal. cf takes the value only on its own command
# line (no file or stdin for it), so it is there while cf runs.
#
#   server/set-secret.sh STRIPE_SECRET_KEY
set -euo pipefail
cd "$(dirname "$0")"
name=${1:?which secret}
if [ -t 0 ]; then
  read -rsp "$name: " value
  echo
else
  value=$(cat)
fi
[ -n "$value" ] || { echo "nothing given" >&2; exit 1; }
npx cf workers secrets update "$name" --worker omacloud --type secret_text --text "$value" >/dev/null
echo "$name is set"
