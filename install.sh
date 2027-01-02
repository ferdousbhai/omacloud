#!/bin/bash
# Install Omacloud on Omarchy from its signed package repository, and keep it
# updating with the system. The README gives the command that runs it: one root
# shell downloads a release's copy of this file to a file of its own, checks
# its SHA-256 against the one written there, and runs that same file. Never
# pipe a download of it into a shell.
#
# Every step is idempotent, so re-running is safe. When Omarchy's own
# [omarchy] repository carries omacloud, it installs from there and adds
# nothing. Otherwise it trusts the package-signing key from this release
# (checked against the fingerprint pinned below), installs omacloud from this
# release's signed repository, adds an Omarchy refresh hook, and then points
# the repository at signed latest releases so `omarchy update` brings future
# versions (pass `--pin-release` to stay on this release). Coding-agent skill
# registration is opt-in (`--with-skill`, or run `omacloud skill install`).
set -euo pipefail

TMPFILES=()
cleanup() {
  local f
  for f in ${TMPFILES[@]+"${TMPFILES[@]}"}; do
    [[ -n $f && ( -e $f || -L $f ) ]] || continue
    rm -f "$f" 2>/dev/null || { (( EUID != 0 )) && sudo rm -f "$f" 2>/dev/null; } || true
  done
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

REPO=omacloud
RELEASE_TAG=v0.0.59
PINNED_RELEASES=https://github.com/ferdousbhai/omacloud/releases/download/$RELEASE_TAG
UPDATES_RELEASES=https://github.com/ferdousbhai/omacloud/releases/latest/download
RELEASES=${OMACLOUD_RELEASES:-$PINNED_RELEASES}
SIGNING_KEY_FINGERPRINT=52130299581DAD685226900CA89CA1A6A1E74251

# --- add_signed_repo (shared) ---
# Trust a project's package-signing key (checked against the pinned
# fingerprint), add its signed pacman repository, and keep the repository
# across `omarchy refresh pacman`, which rewrites /etc/pacman.conf from
# Omarchy's defaults and then runs the user's pre-refresh-pacman hooks.
# Works as root (`sudo bash`) or as a desktop user (sudo inside). Other
# installers carry copies, each pinned by its repository's test; a copy
# is only as safe as its last port, so carry a change to every one.
write_signed_repo_conf() {
  local name="$1" release="$2"
  local conf="/etc/pacman.d/$name.conf" sudo='' conf_tmp
  (( EUID == 0 )) || sudo=sudo
  conf_tmp="$($sudo mktemp "$conf.XXXXXX")"
  TMPFILES+=("$conf_tmp")
  printf '[%s]\nSigLevel = Required DatabaseRequired\nServer = %s\n' "$name" "$release" | $sudo tee "$conf_tmp" >/dev/null
  $sudo chmod 644 "$conf_tmp"
  $sudo mv -f "$conf_tmp" "$conf"
}

add_signed_repo() {
  local name="$1" release="$2" fingerprint="$3"
  local include="Include = /etc/pacman.d/$name.conf"
  local sudo='' key user home uid='' hook_dir
  local -a as_user=()
  (( EUID == 0 )) || sudo=sudo
  key="$(mktemp)"
  TMPFILES+=("$key")
  if ! curl -fsSL "$release/$name-signing-key.asc" -o "$key"; then
    rm -f "$key"
    echo "Could not download the package-signing key from $release." >&2
    return 1
  fi
  # Exactly one primary key, and it is the pinned one: a subkey with the
  # pinned fingerprint, or a second primary bundled alongside, is refused.
  if ! gpg --batch --with-colons --show-keys "$key" 2>/dev/null | awk -F: -v pin="$fingerprint" '
    $1 == "fpr" && after_pub { primary = $10 }
    { after_pub = 0 }
    $1 == "pub" { pubs++; after_pub = 1 }
    END { exit !(pubs == 1 && primary == pin) }
  '; then
    rm -f "$key"
    echo "The downloaded key does not match the pinned fingerprint $fingerprint; nothing was changed." >&2
    return 1
  fi
  $sudo pacman-key --add "$key"
  $sudo pacman-key --lsign-key "$fingerprint"
  rm -f "$key"
  write_signed_repo_conf "$name" "$release"
  # ARM updates replace [omarchy] and everything below its header up to
  # the next section. Keep our Include before repository sections so it
  # cannot be mistaken for part of [omarchy], even on an existing install.
  # Runs in a subshell so its EXIT trap is self-contained when serialized into
  # the hook and never replaces the installer's own trap.
  restore_repo_include() (
    local repo_include=$1 temporary='' new='' run_sudo=''
    (( EUID == 0 )) || run_sudo=sudo
    trap '[[ -z $temporary ]] || rm -f "$temporary" 2>/dev/null || true; [[ -z $new || ( ! -e $new && ! -L $new ) ]] || $run_sudo rm -f "$new" 2>/dev/null || true' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    temporary=$(mktemp)
    awk -v repo_include="$repo_include" '
      $0 == repo_include { next }
      !added && /^[[:space:]]*\[/ && !/^[[:space:]]*\[options\]/ {
        print repo_include
        added = 1
      }
      { print }
      END { if (!added) print repo_include }
    ' /etc/pacman.conf > "$temporary"
    if ! cmp -s "$temporary" /etc/pacman.conf; then
      # Whole or not at all: a new file beside it, preserving ownership and
      # permissions, renamed over it. A symlink (a managed dotfile) or a
      # bind-mounted pacman.conf is written in place instead.
      if [[ ! -L /etc/pacman.conf ]] && new="$($run_sudo mktemp /etc/pacman.conf.XXXXXX 2>/dev/null)"; then
        if $run_sudo tee "$new" < "$temporary" >/dev/null 2>&1 \
          && $run_sudo chown --reference=/etc/pacman.conf "$new" 2>/dev/null \
          && $run_sudo chmod --reference=/etc/pacman.conf "$new" 2>/dev/null \
          && $run_sudo mv -f "$new" /etc/pacman.conf 2>/dev/null; then
          exit 0
        fi
        $run_sudo rm -f "$new" 2>/dev/null || true
      fi
      $run_sudo tee /etc/pacman.conf < "$temporary" >/dev/null
    fi
  )
  restore_repo_include "$include"
  user="${SUDO_USER:-${USER:-$(id -un)}}"
  home="$(getent passwd -- "$user" | cut -d: -f6)" || home=''   # no such account: no hook
  if [[ -n $home && -d $home/.config/omarchy ]]; then
    # The home is the user's: write there as them, so a symlink in it cannot
    # turn root's write onto a system file.
    if (( EUID == 0 )); then
      uid="$(id -u -- "$user" 2>/dev/null)" || uid=''
      [[ -z $uid || $uid == 0 ]] || as_user=(runuser -u "$user" --)
    fi
    if (( EUID != 0 )) || [[ -n $uid ]]; then
      hook_dir="$home/.config/omarchy/hooks/pre-refresh-pacman.d"
      "${as_user[@]}" mkdir -p "$hook_dir"
      # The user's shell reads the pipe it inherits (root's pipe cannot be
      # reopened by path once runuser drops privileges), and mv replaces the
      # hook file, never writing through a link there.
      {
        printf '%s\n' '#!/bin/bash' 'set -euo pipefail' \
          "# Restore the [$name] repository before Omarchy's ARM source rewrite."
        declare -f restore_repo_include
        printf 'restore_repo_include %q\n' "$include"
      } | "${as_user[@]}" bash -c 'set -euo pipefail; umask 022; t=$(mktemp "$1.XXXXXX"); trap '\''rm -f "$t"'\'' EXIT; cat >"$t" && chmod 755 "$t" && mv -fT "$t" "$1"' _ "$hook_dir/$name"
    fi
  fi
  $sudo pacman -Sy
}
# --- end add_signed_repo ---

with_skill=0
pin_release=0
for arg in "$@"; do
  case $arg in
    --with-skill) with_skill=1 ;;
    --pin-release) pin_release=1 ;;
    *)
      echo "Unknown option '$arg'. Usage: install.sh [--with-skill] [--pin-release]" >&2
      exit 1
      ;;
  esac
done

if ! command -v pacman >/dev/null; then
  echo "pacman not found: this installer is for Omarchy." >&2
  exit 1
fi
# GitHub release assets share one flat directory, so each architecture has
# its own database name. Keep the original x86_64 name for existing installs.
case "$(uname -m)" in
  x86_64) ;;
  aarch64) REPO=omacloud-aarch64 ;;
  *)
    echo "Unsupported architecture: $(uname -m). Omacloud supports x86_64 and aarch64; nothing was changed." >&2
    exit 1
    ;;
esac
if [[ ! $SIGNING_KEY_FINGERPRINT =~ ^[0-9A-F]{40}$ ]]; then
  echo "This copy of install.sh has no signing key pinned; nothing was changed." >&2
  exit 1
fi

# Replace /etc/pacman.conf atomically with the contents of $1, preserving its
# ownership and permissions. A symlink or bind mount falls back to in-place.
write_pacman_conf() {
  local temporary=$1 sudo='' new=''
  (( EUID == 0 )) || sudo=sudo
  if cmp -s "$temporary" /etc/pacman.conf; then
    return 0
  fi
  if [[ ! -L /etc/pacman.conf ]] && new="$($sudo mktemp /etc/pacman.conf.XXXXXX 2>/dev/null)"; then
    TMPFILES+=("$new")
    if $sudo tee "$new" < "$temporary" >/dev/null 2>&1 \
      && $sudo chown --reference=/etc/pacman.conf "$new" 2>/dev/null \
      && $sudo chmod --reference=/etc/pacman.conf "$new" 2>/dev/null \
      && $sudo mv -f "$new" /etc/pacman.conf 2>/dev/null; then
      return 0
    fi
    $sudo rm -f "$new" 2>/dev/null || true
  fi
  $sudo tee /etc/pacman.conf < "$temporary" >/dev/null
}

# Remove a repository this installer added: its pacman.conf Include, its
# file and its Omarchy hook. The signing key stays trusted; it signs nothing
# else.
remove_repo() {
  local name="$1" sudo='' include temporary user home uid=''
  local -a as_user=()
  (( EUID == 0 )) || sudo=sudo
  include="Include = /etc/pacman.d/$name.conf"
  if [[ -f /etc/pacman.conf ]] && grep -qxF "$include" /etc/pacman.conf; then
    temporary="$(mktemp)"
    TMPFILES+=("$temporary")
    awk -v repo_include="$include" '$0 != repo_include { print }' /etc/pacman.conf > "$temporary"
    write_pacman_conf "$temporary"
    rm -f "$temporary"
  fi
  $sudo rm -f "/etc/pacman.d/$name.conf"
  user="${SUDO_USER:-${USER:-$(id -un)}}"
  home="$(getent passwd -- "$user" | cut -d: -f6)" || home=''
  if [[ -n $home && $home == /* ]]; then
    if (( EUID == 0 )); then
      uid="$(id -u -- "$user" 2>/dev/null)" || uid=''
      [[ -z $uid || $uid == 0 ]] || as_user=(runuser -u "$user" --)
    fi
    if (( EUID != 0 )) || [[ -n $uid ]]; then
      # The home is the user's: drop privileges to them (never unlink inside
      # $home as root for a non-root account) and reject symlinks or unexpected
      # ownership on every path component down to the hook file.
      "${as_user[@]}" bash -c '
        set -euo pipefail
        home=${1%/} name=$2
        [[ -n $home && -n $name && $name != */* && $name != . && $name != .. ]] || exit 0
        [[ ! -L $home && -d $home && $(stat -c %u "$home") == "$EUID" ]] || exit 0
        dir=$home
        for part in .config omarchy hooks pre-refresh-pacman.d; do
          dir=$dir/$part
          [[ ! -L $dir && -d $dir ]] || exit 0
          owner=$(stat -c %u "$dir")
          if [[ $part == pre-refresh-pacman.d ]]; then
            [[ $owner == "$EUID" ]] || exit 0
          else
            [[ $owner == "$EUID" || $owner == 0 ]] || exit 0
          fi
        done
        hook=$dir/$name
        [[ ! -L $hook && -f $hook && $(stat -c %u "$hook") == "$EUID" ]] && rm -f -- "$hook" || true
      ' _ "$home" "$name"
    fi
  fi
}

# Before its rename this was OneCloud, from an [onecloud] repository with
# its own pacman.conf Include and Omarchy hook: those go, and so does the
# old package (its setup doesn't carry over; set up again in the app).
remove_onecloud() {
  local sudo=''
  (( EUID == 0 )) || sudo=sudo
  if pacman -Q onecloud >/dev/null 2>&1; then
    echo "Removing OneCloud, the earlier name"
    $sudo pacman -Rns --noconfirm onecloud
  fi
  remove_repo onecloud
}
# first: syncing would fail on the old repository, which no longer exists
remove_onecloud

# Earlier installers added the x86_64 repository even on ARM. Leaving it
# enabled would keep exposing incompatible packages during system updates.
[[ $REPO != omacloud-aarch64 ]] || remove_repo omacloud

# Omarchy's own repository is named exactly [omarchy] (pkgs.omarchy.org, on
# both architectures) and comes first in its pacman.conf. pacman takes a
# package from the first repository that has it, whatever the version, so
# once [omarchy] carries omacloud, a repository of ours appended after it
# would never be used for omacloud. Install from [omarchy] then, and drop
# ours rather than leave a shadowed copy that looks like it is in charge.
omarchy_provides_omacloud() {
  local sudo=''
  (( EUID == 0 )) || sudo=sudo
  pacman-conf --repo-list 2>/dev/null | grep -qx omarchy || return 1
  $sudo pacman -Sy >/dev/null
  pacman -Sl omarchy 2>/dev/null | awk '$2 == "omacloud" { found = 1 } END { exit !found }'
}

used_own_repo=0
if omarchy_provides_omacloud; then
  echo "Omarchy's [omarchy] repository provides omacloud; installing from it"
  for name in omacloud omacloud-aarch64; do
    if [[ -e /etc/pacman.d/$name.conf ]] || grep -qxF "Include = /etc/pacman.d/$name.conf" /etc/pacman.conf; then
      echo "Removing the [$name] repository an earlier install added: pacman uses [omarchy] for omacloud"
      remove_repo "$name"
    fi
  done
else
  echo "Adding the [$REPO] repository"
  # The shared helper downloads a key named after its repository, so releases
  # publish the same pinned key under both repository names.
  add_signed_repo "$REPO" "$RELEASES" "$SIGNING_KEY_FINGERPRINT"
  used_own_repo=1
fi

echo "Installing omacloud"
if command -v omarchy-pkg-add >/dev/null; then
  # Omarchy's pacman hook aborts a direct `pacman -Syu` (system upgrades go
  # through `omarchy update`), so install the way Omarchy installs its own
  # apps; the next `omarchy update` brings everything current.
  omarchy-pkg-add omacloud
else
  # Upgrade and install in one transaction: installing from freshly synced
  # databases without upgrading is Arch's unsupported partial upgrade.
  if (( EUID == 0 )); then
    pacman -Syu --needed --noconfirm omacloud
  else
    sudo pacman -Syu --needed --noconfirm omacloud
  fi
fi

# Initial installation used this release's pinned repository; now point future
# `omarchy update` runs at signed latest releases unless `--pin-release` was asked.
if (( used_own_repo && ! pin_release )) && [[ -z ${OMACLOUD_RELEASES:-} && $RELEASES == "$PINNED_RELEASES" ]]; then
  write_signed_repo_conf "$REPO" "$UPDATES_RELEASES"
fi

user="${SUDO_USER:-${USER:-$(id -un)}}"
home="$(getent passwd -- "$user" | cut -d: -f6)" || home=''
as_user=()
if (( EUID == 0 )) && [[ -n $home ]]; then
  uid="$(id -u -- "$user" 2>/dev/null)" || uid=''
  [[ -z $uid || $uid == 0 ]] || as_user=(runuser -u "$user" --)
fi
skill_note=''
if (( with_skill )); then
  if [[ -n $home ]] && "${as_user[@]}" env HOME="$home" PATH="$PATH:/usr/bin" omacloud skill install >/dev/null 2>&1; then
    skill_note='Coding agents have the omacloud skill (take it out with: omacloud skill remove)'
  else
    skill_note='The agent skill was not installed. To see why: omacloud skill install'
  fi
elif [[ -z $home ]] || ! "${as_user[@]}" test -f "$home/.agents/skills/omacloud/SKILL.md" 2>/dev/null; then
  skill_note='Optional coding-agent skill: omacloud skill install'
fi

cat <<'EOT'

Done. Open Omacloud from the app launcher (Super+Space) to set it up. Your
own Google Drive or Dropbox costs nothing more; in a terminal that's:
omacloud init --provider gdrive
EOT
[[ -z $skill_note ]] || printf '%s\n' "$skill_note"
echo 'Updates arrive with the rest of the system through omarchy update.'
