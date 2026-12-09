#!/bin/bash
# Install Omacloud on Omarchy from its signed package repository, and keep it
# updating with the system. The README gives the command that runs it: one root
# shell downloads a release's copy of this file to a file of its own, checks
# its SHA-256 against the one written there, and runs that same file. Never
# pipe a download of it into a shell.
#
# Every step is idempotent, so re-running is safe. When Omarchy's own
# [omarchy] repository carries omacloud, it installs from there and adds
# nothing. Otherwise it trusts the package-signing key (checked against the
# fingerprint pinned below), adds the [omacloud] repository, installs an
# Omarchy hook that restores it after `omarchy refresh pacman` rewrites
# /etc/pacman.conf, and installs omacloud. Either way `omarchy update` brings
# new versions from then on.
set -euo pipefail

REPO=omacloud
RELEASES=https://github.com/ferdousbhai/omacloud/releases/latest/download
SIGNING_KEY_FINGERPRINT=52130299581DAD685226900CA89CA1A6A1E74251

# --- add_signed_repo (shared) ---
# Trust a project's package-signing key (checked against the pinned
# fingerprint), add its signed pacman repository, and keep the repository
# across `omarchy refresh pacman`, which rewrites /etc/pacman.conf from
# Omarchy's defaults and then runs the user's pre-refresh-pacman hooks.
# Works as root (`sudo bash`) or as a desktop user (sudo inside). Other
# installers carry copies, each pinned by its repository's test; a copy
# is only as safe as its last port, so carry a change to every one.
add_signed_repo() {
  local name="$1" release="$2" fingerprint="$3"
  local conf="/etc/pacman.d/$name.conf" include="Include = /etc/pacman.d/$name.conf"
  local sudo='' key user home hook_dir as_user
  (( EUID == 0 )) || sudo=sudo
  key="$(mktemp)"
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
  printf '[%s]\nSigLevel = Required DatabaseRequired\nServer = %s\n' "$name" "$release" | $sudo tee "$conf" >/dev/null
  # ARM updates replace [omarchy] and everything below its header up to
  # the next section. Keep our Include before repository sections so it
  # cannot be mistaken for part of [omarchy], even on an existing install.
  restore_repo_include() {
    local include=$1 temporary sudo=''
    (( EUID == 0 )) || sudo=sudo
    temporary=$(mktemp)
    awk -v repo_include="$include" '
      $0 == repo_include { next }
      !added && /^[[:space:]]*\[/ && !/^[[:space:]]*\[options\]/ {
        print repo_include
        added = 1
      }
      { print }
      END { if (!added) print repo_include }
    ' /etc/pacman.conf > "$temporary"
    if ! cmp -s "$temporary" /etc/pacman.conf; then
      # Whole or not at all: a new file beside it, renamed over it. Where that
      # cannot be (pacman.conf is itself a mount), written in place as before.
      local new=/etc/pacman.conf.new.$$
      # A link (a managed dotfile) is written through, not replaced by a file.
      if [[ -L /etc/pacman.conf ]] || ! { $sudo install -m 644 "$temporary" "$new" && $sudo mv -f "$new" /etc/pacman.conf; } 2>/dev/null; then
        $sudo rm -f "$new" 2>/dev/null || true
        $sudo tee /etc/pacman.conf < "$temporary" >/dev/null
      fi
    fi
    rm -f "$temporary"
  }
  restore_repo_include "$include"
  user="${SUDO_USER:-${USER:-$(id -un)}}"
  home="$(getent passwd "$user" | cut -d: -f6)" || home=''   # no such account: no hook
  if [[ -n $home && -d $home/.config/omarchy ]]; then
    # The home is the user's: write there as them, so a symlink in it cannot
    # turn root's write onto a system file.
    as_user=()
    if (( EUID == 0 )) && [[ $(id -u "$user") != 0 ]]; then
      as_user=(runuser -u "$user" --)
    fi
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
    } | "${as_user[@]}" bash -c 'umask 022; t=$(mktemp "$1.XXXXXX") && cat >"$t" && chmod 755 "$t" && mv -fT "$t" "$1"' _ "$hook_dir/$name"
  fi
  $sudo pacman -Sy
}
# --- end add_signed_repo ---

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

# Remove a repository this installer added: its pacman.conf Include, its
# file and its Omarchy hook. The signing key stays trusted; it signs nothing
# else.
remove_repo() {
  local name="$1" sudo='' include rest user home
  (( EUID == 0 )) || sudo=sudo
  include="Include = /etc/pacman.d/$name.conf"
  if grep -qxF "$include" /etc/pacman.conf; then
    rest="$(grep -vxF "$include" /etc/pacman.conf || true)"
    printf '%s\n' "$rest" | $sudo tee /etc/pacman.conf >/dev/null
  fi
  $sudo rm -f "/etc/pacman.d/$name.conf"
  user="${SUDO_USER:-${USER:-$(id -un)}}"
  home="$(getent passwd "$user" | cut -d: -f6)"
  [[ -z $home ]] || $sudo rm -f "$home/.config/omarchy/hooks/pre-refresh-pacman.d/$name"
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

cat <<EOT

Done. Set up this computer with "Omacloud" in the app launcher (Super +
Space), or in a terminal (you'll need your own Dropbox or storage bucket):
omacloud init --help
Updates arrive with the rest of the system through:
omarchy update
EOT
