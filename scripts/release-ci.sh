#!/usr/bin/env bash
# Sign and publish native CI packages from a regular terminal. The private
# key stays in the local GPG keyring; GitHub verifies installation afterward.
set -euo pipefail
cd "$(dirname "$0")/.."
repository=ferdousbhai/omacloud
version=${1:?Usage: scripts/release-ci.sh <version> [successful-ci-run-id]}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "Invalid version." >&2; exit 1; }
for command in gh curl unzip gpg repo-add bsdtar python3; do
  command -v "$command" >/dev/null || { echo "$command is required." >&2; exit 1; }
done
# GitHub over a flaky connection: a read that's safe to repeat gets a
# deadline and up to five tries. Publishing itself runs once.
retry() { # seconds command...
  local seconds=$1 attempt
  shift
  for attempt in 1 2 3 4 5; do
    timeout "$seconds" "$@" && return
    ((attempt < 5)) || break
    echo "GitHub didn't answer; trying again ($attempt of 4)" >&2
    sleep "$attempt"
  done
  return 1
}
source_commit=$(retry 60 gh api "repos/$repository/commits/main" --jq .sha)
# CI runs only when a release starts it: build main's commit now unless a run is named.
run=${2:-}
if [[ -z $run ]]; then
  # the run dispatched now, not an earlier one for the same commit
  newest() {
    retry 60 gh run list --repo "$repository" --workflow ci.yml --event workflow_dispatch --commit "$source_commit" \
      --limit 1 --json databaseId --jq '.[0].databaseId // empty'
  }
  before=$(newest)
  gh workflow run ci.yml --repo "$repository" --ref main
  for _ in $(seq 1 30); do
    run=$(newest)
    [[ -n $run && $run != "$before" ]] && break
    run=
    sleep 5
  done
fi
[[ $run =~ ^[0-9]+$ ]] || { echo "No CI run started for main; run this command again." >&2; exit 1; }
echo "Waiting for CI run $run"
gh run watch "$run" --repo "$repository" --exit-status >/dev/null || true
# Only a run started this way will do: a push's run checks what the push changed (bin/check --changed) and builds
# no packages, and this one runs every check.
run_info=$(retry 60 gh run view "$run" --repo "$repository" --json event,headBranch,headSha,status,conclusion --jq '[.event,.headBranch,.headSha,.status,.conclusion] | @tsv')
[[ $run_info == $'workflow_dispatch\tmain\t'"$source_commit"$'\tcompleted\tsuccess' ]] \
  || { echo "The run must be a successful CI build of the current main commit." >&2; exit 1; }

mkdir -p dist
staging=$(mktemp -d "$PWD/dist/release-$version.XXXXXX")
assets=$staging/assets
mkdir "$assets"
echo "Preparing release assets in $assets"
for path in Cargo.toml CHANGELOG.md install.sh README.md; do
  content=$(retry 60 gh api "repos/$repository/contents/$path?ref=$source_commit" --jq .content)
  base64 --decode <<< "$content" > "$staging/$path"
done
version_re=${version//./\\.}
grep -qxF "version = \"$version\"" "$staging/Cargo.toml" \
  || { echo "The requested version does not match main." >&2; exit 1; }
grep -q "^## ${version_re}\([ (]\|$\)" "$staging/CHANGELOG.md" \
  || { echo "The changelog does not contain $version." >&2; exit 1; }
grep -qxF "RELEASE_TAG=v$version" "$staging/install.sh" \
  || { echo "install.sh does not pin RELEASE_TAG=v$version; bump it (and the pinned SHA-256s) before releasing." >&2; exit 1; }
# The README's install command names a release and the SHA-256 its install.sh must have (bin/check-install-command
# holds that to the tree's file). The release it names is this one, or an earlier one that published this same file.
pinned=$(sed -n 's|^  curl -fsSLo "\$f" https://github.com/.*/releases/download/v\([0-9.]*\)/install.sh \&\&$|\1|p' "$staging/README.md" | sort -u)
if [[ $pinned != "$version" ]]; then
  [[ $pinned =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
    && retry 60 gh api "repos/$repository/contents/install.sh?ref=v$pinned" --jq .content | base64 --decode | cmp -s - "$staging/install.sh" \
    || { echo "The README installs from v${pinned:-?}, whose install.sh is not this release's. Point it at v$version (and its SHA-256), then release." >&2; exit 1; }
fi
fingerprint=$(sed -n 's/^SIGNING_KEY_FINGERPRINT=//p' "$staging/install.sh")
[[ $fingerprint =~ ^[0-9A-F]{40}$ ]] || { echo "Invalid pinned fingerprint." >&2; exit 1; }
gpg --batch --list-secret-keys "$fingerprint" >/dev/null 2>&1 \
  || { echo "The pinned signing key is unavailable in the local keyring." >&2; exit 1; }
export GPGKEY=$fingerprint

# GitHub serves artifacts from Azure storage, where a connection often drops
# partway; `gh run download` would start over each time. curl resumes the zip
# where a try stopped, asking for a fresh short-lived URL each time.
download_artifact() { # name directory
  local id size url attempt zip=$staging/$1.zip
  read -r id size < <(retry 60 gh api "repos/$repository/actions/runs/$run/artifacts" \
    --jq ".artifacts[] | select(.name == \"$1\") | \"\\(.id) \\(.size_in_bytes)\"") || true
  [[ ${id:-} =~ ^[0-9]+$ ]] || { echo "CI run $run has no $1 artifact." >&2; return 1; }
  for attempt in $(seq 1 20); do
    [[ $(stat -c %s "$zip" 2>/dev/null || echo 0) == "$size" ]] && break
    # the token goes in a header read from a pipe, not on curl's command line
    url=$(timeout 60 curl -fsS -o /dev/null -w '%{redirect_url}' \
      -H @<(printf 'Authorization: Bearer %s\n' "$(gh auth token)") \
      "https://api.github.com/repos/$repository/actions/artifacts/$id/zip") || url=
    [[ -n $url ]] && timeout 120 curl -fsS -C - --connect-timeout 15 --speed-time 20 \
      --speed-limit 1000 -o "$zip" "$url" && continue
    echo "Download of $1 cut short at $(stat -c %s "$zip" 2>/dev/null || echo 0) of $size bytes; resuming" >&2
    sleep 2
  done
  [[ $(stat -c %s "$zip" 2>/dev/null || echo 0) == "$size" ]] \
    || { echo "Could not download $1." >&2; return 1; }
  unzip -q -o "$zip" -d "$2"
}

# Validate both artifacts before signing either one.
for architecture in x86_64 aarch64; do
  artifact=$staging/$architecture
  download_artifact "omacloud-$architecture" "$artifact"
  [[ $(cat "$artifact/source-commit.txt") == "$source_commit" ]] \
    || { echo "$architecture was built from a different commit." >&2; exit 1; }
  package="omacloud-$version-1-$architecture.pkg.tar.zst"
  metadata=$(bsdtar -xOf "$artifact/$package" .PKGINFO)
  for field in 'pkgname = omacloud' "pkgver = $version-1" "arch = $architecture"; do
    grep -qxF "$field" <<< "$metadata" || { echo "$package: expected $field" >&2; exit 1; }
  done
  cp "$artifact/$package" "$assets/"
done

for architecture in x86_64 aarch64; do
  package=$assets/omacloud-$version-1-$architecture.pkg.tar.zst
  gpg --local-user "$fingerprint" --detach-sign "$package"
  gpg --verify "$package.sig" "$package"
  database=omacloud
  [[ $architecture == x86_64 ]] || database=omacloud-aarch64
  (cd "$assets" && repo-add --sign --verify "$database.db.tar.gz" "$(basename "$package")")
  # GitHub assets need regular files instead of repo-add's symlinks.
  for name in db files; do
    python3 - "$assets/$database.$name" <<'PY'
from pathlib import Path
import sys
path = Path(sys.argv[1])
for target in (path, Path(str(path) + '.sig')):
    contents = target.read_bytes()
    target.unlink()
    target.write_bytes(contents)
PY
  done
  gpg --batch --armor --export "$fingerprint" > "$assets/$database-signing-key.asc"
  # pacman-key won't sign a key without a user ID locally: installs would fail
  gpg --batch --with-colons --show-keys "$assets/$database-signing-key.asc" | grep -q '^uid:' \
    || { echo "The exported signing key has no user ID; not releasing." >&2; exit 1; }
done
cp "$staging/install.sh" "$assets/install.sh"
awk -v v="## ${version_re}" '$0 ~ "^"v"([ (]|$)" {on=1; next} /^## / && on {exit} on' "$staging/CHANGELOG.md" > "$staging/notes.md"
# The install command checks the installer before running it as root: this release's file, by its SHA-256, in a
# file of root's own that it then runs.
cat >> "$staging/notes.md" <<NOTES

Install on x86_64 or aarch64 Omarchy:

\`\`\`sh
sudo bash -c 'f=\$(mktemp) && trap "rm -f \$f" EXIT &&
  curl -fsSLo "\$f" https://github.com/$repository/releases/download/v$version/install.sh &&
  echo "$(sha256sum "$staging/install.sh" | cut -d' ' -f1)  \$f" | sha256sum -c && bash "\$f"'
\`\`\`
NOTES
# Recheck main after download/signing so a concurrent change cannot be
# mistaken for the tested source. No release exists until this point.
[[ $(retry 60 gh api "repos/$repository/commits/main" --jq .sha) == "$source_commit" ]] \
  || { echo "Main moved; use its new successful CI build before publishing." >&2; exit 1; }
gh release create "v$version" "$assets/"* --repo "$repository" --target "$source_commit" \
  --title "Omacloud $version" --notes-file "$staging/notes.md" --latest
echo "Published v$version; watch the Release verification workflow."
echo "Confirmed package defects remove the release and tag; infrastructure failures retain them."
# Omarchy's repository builds from the tag's tarball; carry the release there.
# The release stands either way, so a failure here only warns.
bash scripts/omarchy-pkgs.sh "$version" \
  || echo "Warning: the Omarchy recipe was not updated; run scripts/omarchy-pkgs.sh $version again." >&2
