# Contributing

See [AGENTS.md](AGENTS.md#layout) for repo layout and [docs/design.md](docs/design.md) for architecture.

## Local checks

Enable the pre-push hook once per clone: `git config core.hooksPath .githooks` (runs `bin/check --changed` against remote base; `NO_CHECK=1` skips; `CHECK_ALL=1` forces all groups; `bin/check --changed --list [BASE]` previews). Rules live in `bin/check-changed`; unmapped paths trigger a full run.

```sh
bin/check                                                    # full suite
cargo fmt --all                                              # CI checks formatting
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cd server && npm ci && npm run check                         # Worker types + tests (deploy: server/deploy.sh)
```

- `omacloud-app` requires `gtk4` (`libgtk-4-dev`) and fetches `omui` at the revision pinned in `crates/omacloud-app/Cargo.toml`.
- If `/tmp` is small, set `CARGO_TARGET_DIR` under `~/.cache`.
- OpenDAL builds include S3 and patched Dropbox only (omits REST, rclone, and other backends; see `vendor/rustic_backend/OMACLOUD.md` and `vendor/opendal-service-dropbox/OMACLOUD.md`). Local paths need no remote backend.

## End-to-end and provider tests

- `scripts/s3-sync.sh [omacloud-bin]`: full bucket lifecycle on `scripts/fake-s3.py` (convergence, rotation, `--coordination-bucket`, key rotation). `fake-s3.py` enforces create-only writes and retired keys without checking signatures; verify a real S3 provider with 3 empty buckets:
  ```sh
  S3_ENDPOINT=... S3_KEY=... S3_SECRET=... S3_KEY2=... S3_SECRET2=... \
  S3_BUCKET=... S3_BUCKET2=... S3_BUCKET3=... scripts/s3-sync.sh
  ```
- `scripts/restic-compat.sh`: restores via upstream `restic` (set `RESTIC` to a wrapper if needed). `bin/check` requires `restic` unless `NO_RESTIC=1`.
- `scripts/s3-choices.sh`, `scripts/gdrive-sync.sh` (`fake-gdrive.py`), `scripts/hosted-storage.sh` (`scripts/hosted/fake-site.py`): daemon/provider E2E checks in `bin/check`.
- `scripts/dropbox-sync.sh`: manual real-Dropbox test (requires browser OAuth; not in `bin/check`).
- `scripts/web-files.sh`: builds WASM (`rustup target add wasm32-unknown-unknown` once), runs `fake-s3.py` with CORS and a daemon, and tests full read/upload round-trip. For real Dropbox, test with `init --provider dropbox --root /some-test-folder`.
- `scripts/bar-widget.sh`: runs `qmllint` and headless Quickshell against `scripts/bar-widget/` stand-ins. Test locally on your bar with `OMACLOUD_BAR_PLUGIN=$PWD/contrib/omarchy-plugin target/debug/omacloud bar on`, write test lines to `$XDG_RUNTIME_DIR/omacloud/bar.json` (`{"state":"syncing","text":"x","at":<unix>}`), then `omacloud bar off` and remove `bar-decided` from the data dir.

## App QA and previews

- **Scripted QA:** `crates/omacloud-app/dev/qa.sh <app> <script> [dir]` drives a `--features qa` build through `dev/qa/*.jsonl` on a private `gtk4-broadwayd` display against `dev/fake-omacloud` (no windows opened; any GLib warning fails). Release builds omit `qa`. `docs/overview.png` comes from `dev/qa/account.jsonl`'s `overview.png`.
- **Visual previews:** `crates/omacloud-app/dev/preview.sh <dir> [theme-dir]` runs in nested Hyprland with private `HOME`/DBus against `dev/fake-omacloud` (controlled via `OMACLOUD_PREVIEW_STEPS`; logs CLI calls to `<dir>/calls.log`).
- **Manual run:** set `OMACLOUD_CONFIG`, `OMACLOUD_BIN`, and optionally `OMACLOUD_APP`, then run `target/debug/omacloud open [page]`. Turn off the setup wizard's settings switch before Continue on real test storage so host Wi-Fi keys are not uploaded.

## Packaging and link checks

`bin/check` runs all `scripts/tests/*.py` suites: `installer.py` (arch selection, repo migration, `[omarchy]` deferral), `verify-release.py`, `omarchy-recipe.py` (parity between `pkgbuild/PKGBUILD` and `packaging/omarchy-pkgs/omacloud/PKGBUILD`), `omarchy-pkgs.py`, `check-links.py`, `install-command.py`, and `release-ci.py`.

`scripts/check-links.sh 2.39` runs in both PKGBUILDs and on debug binaries in `bin/check`: binaries may link only allowlisted libraries and must not require glibc > 2.39. Adding a linked library is an explicit decision there.

## Releases

1. Commit `Release X.Y.Z` to `main`: bump `version` in `Cargo.toml`, run `cargo update --workspace` for `Cargo.lock`, rename `## Unreleased` to `## X.Y.Z (date)` in `CHANGELOG.md`, and bump `RELEASE_TAG=vX.Y.Z` in `install.sh` (and its version assertions in `scripts/tests/installer.py`).
2. Update `install.sh`'s pinned version (`vX.Y.Z`) and SHA-256 across all pages (`README.md`, `plugin/skills/omacloud/SKILL.md`, `web/index.html`, `server/src/pages.ts`). `bin/check-install-command` verifies tagged pins against that tag's `install.sh` and untagged pins against the working tree, and forbids piping downloads into a shell anywhere outside `vendor/`; `scripts/release-ci.sh` and `scripts/verify-release.sh` both refuse a release whose `install.sh` does not pin `RELEASE_TAG=vX.Y.Z`.
3. With the local GPG signing key imported (never leaves the host), run:
   ```sh
   scripts/release-ci.sh <version> [successful-ci-run-id]
   ```
   Requires `gh`, `curl`, `unzip`, `gpg`, `repo-add`, `bsdtar`, `python3`. Dispatches full `workflow_dispatch` CI on `main`, downloads native `x86_64`/`aarch64` packages, verifies provenance, signs packages and repo DBs, publishes the GitHub release, triggers `.github/workflows/release-verification.yml` (confirmed post-install defects delete the release/tag; infra/installer failures keep them), and runs `scripts/omarchy-pkgs.sh <version>` (updates `omacom/omarchy-pkgs#778` while open, or opens a PR only when the recipe changes beyond `pkgver`/`sha256sums`; supports `--dry-run`). Do not push to `main` while releasing.

### Local package build and verification

- `scripts/build-package.sh <arch> <version> [out-dir]` matches CI's container build (needs Docker; ARM needs `ARM_VERIFY_IMAGE`).
- `scripts/verify-release.sh` needs an Arch Linux ARM Docker image with `pacman` and `archlinuxarm-keyring`:
  ```sh
  curl -fL https://ca.us.mirror.archlinuxarm.org/os/ArchLinuxARM-aarch64-latest.tar.gz -o /tmp/omacloud-arch-arm.tar.gz
  docker import --platform linux/arm64 /tmp/omacloud-arch-arm.tar.gz omacloud-arch-arm
  ```
- **Reproducibility** (from 0.0.4): binaries are byte-identical across builders (cargo path remapped to `/cargo`; only `.BUILDINFO`/`.MTREE` vary with build dir). Check with `makerepropkg` or:
  ```sh
  git clone --branch v<version> https://github.com/ferdousbhai/omacloud && cd omacloud/pkgbuild
  SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) makepkg --nocheck
  ```

## Hygiene

- Secrets come from env vars ([AGENTS.md](AGENTS.md#conventions)) or no-echo prompts, never CLI args.
- Kill test processes with `pkill -x` or PID (never `pkill -f`); guard `rm -rf "${dir:?}"/...`.
