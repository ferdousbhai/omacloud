# Omacloud

End-to-end encrypted sync of files, Omarchy settings, package lists, and keys across Omarchy computers on plain restic (hosted R2, Google Drive, Dropbox, S3, or local folder). Docs: [README.md](README.md), [docs/providers.md](docs/providers.md), [docs/design.md](docs/design.md), [docs/format.md](docs/format.md), [CONTRIBUTING.md](CONTRIBUTING.md).

## Layout

| Path | Ownership and invariants |
|---|---|
| `crates/omacloud-core/src/` | Core engine: `sync.rs` (bidirectional sync, tidy, choices, conflict handling), `head.rs` (signed heads, `Coordinator`, `DirCoordinator`), `bucket.rs` (`BucketCoordinator`, S3/Dropbox, web links, inbox), `storage/` (native S3 SigV4, Dropbox API v2, and local filesystem backends), `gdrive.rs` (`GdriveBackend`, `GdriveCoordinator`), `curl.rs` + `http.rs` + `net.rs` (pooled HTTP/1.1 client over system `libcurl.so.4` with fail-fast host gating), `devices.rs` + `account.rs` (recovery code, device chain), `epoch.rs` (repo keys, rotation, grants), `bucket_key.rs` (storage key rotation), `secrets.rs` (root-sealed SSH/GPG bundle), `inbox.rs` (browser upload envelope/verification), `settings.rs` + `dots-manifest` + `agents.rs` + `merged.rs` + `chromium/` + `wifi.rs` + `theme.rs` (settings/document sync), `repo.rs` (`RepoSpec`), `ignore.rs`, `throttle.rs`. Integration tests: `crates/omacloud-core/tests/`. |
| `crates/omacloud/src/` | CLI and `watch` daemon: `main.rs` (subcommands, `Config`, `WebCode`), `daemon.rs` (poll loop, pacing, restarts), `doorbell.rs` (UDP peer wakeups on port 41760), `mcp.rs` (built-in Streamable HTTP + OAuth 2.1 MCP server for tunnelled remote AI apps), `uploads.rs` (inbox ingestion), `plan.rs` (hosted storage & Stripe client), `dropbox.rs`, `gdrive.rs`, `loopback.rs` (OAuth loopback), `output.rs` (JSON/text envelope), `fail.rs` (error codes/kinds), `agent_skill.rs` (embedded `SKILL.md` installer; shared across products, verified by `bin/check-shared-support`), `alerts.rs`, `bar.rs`, `power.rs`, `signals.rs`. Tests: `crates/omacloud/tests/cli.rs`. |
| `crates/omacloud-app/` | GTK4 app using revision-pinned [omui](https://github.com/ferdousbhai/omui) (no `libadwaita`: incompatible in one process). Shells out to `omacloud --json` (`init` and `join-code` via PTY); parses stdout `data` and last-line stderr `error.code`. Keep CLI JSON stable. All UI strings go through `tr`/`trn` in `src/i18n/en.json` (checked by test); `README.md` shortcuts table is asserted by test in `src/main.rs`. Installed at `/usr/lib/omacloud/omacloud-app`, launched by `omacloud open [page]` (Wayland app ID `omacloud`; GApplication ID `com.ferdousbhai.Omacloud`). `dev/qa.sh` (`--features qa`, `dev/qa/*.jsonl`, `dev/fake-omacloud`) runs in `bin/check`; `dev/preview.sh` renders nested Hyprland shots. |
| `crates/omacloud-web/`, `web/` | Browser reader/uploader (`omacloud.computer`): zero-I/O WASM crate (`lib.rs`, `link.rs`, `upload.rs`, `abi.rs`; must build for `wasm32-unknown-unknown`, no `rustic_core`) + static UI (`web/`). Tested via `scripts/web-files.sh`. See [web/README.md](web/README.md). |
| `vendor/` | Patched `rustic_core` 0.13 (Padmé pack padding, `splice_tree`, blocking-only `backon`) wired via `[patch.crates-io]`. See `vendor/rustic_core/OMACLOUD.md`. |
| `server/` | Cloudflare Worker (`omacloud.computer`, TypeScript, `cf` CLI). Serves built `web/` (`server/build-files.sh` -> untracked `server/public/`), static pages, `/google/token` stateless OAuth secret pass-through, D1/R2/Stripe hosted storage (`paid.ts`, `storage.ts`), and opt-in split-key remote MCP (`mcp.ts`, `mcp-vault.ts`, `omacloud_web.wasm`, zero vault keys stored at rest in D1). See [server/README.md](server/README.md). |
| `bin/`, `scripts/` | `bin/check` (full suite), `bin/check-changed` (diff-scoped runner; unmapped paths run everything; verified by `bin/check-changed-test`), `bin/check-install-command`, `bin/check-plugin-listing`, `bin/check-shared-support`. E2E checks: `s3-sync.sh` (`fake-s3.py`), `gdrive-sync.sh` (`fake-gdrive.py`), `s3-choices.sh`, `restic-compat.sh`, `bar-widget.sh`, `hosted-storage.sh`, `dropbox-sync.sh` (manual). Packaging tests: `scripts/tests/*.py`. |
| `pkgbuild/`, `packaging/omarchy-pkgs/` | Arch and Omarchy PKGBUILDs (keep in sync). Both run `scripts/check-links.sh 2.39` (allowlisted shared libs, glibc <= 2.39). |
| `contrib/`, `plugin/`, `manifest.json` | Systemd user unit, `.desktop`/`.svg`, Omarchy bar widget (`contrib/omarchy-plugin/`; `i18n/en.json` checked against `bar.rs`), root marketplace `manifest.json`, embedded `plugin/skills/omacloud/SKILL.md`. |

## Commands

```sh
bin/check                                # full suite (lint, tests, app QA, E2E, server, packaging)
bin/check --changed [BASE]               # changed-group subset (--list previews; CHECK_ALL=1 runs all)
git config core.hooksPath .githooks      # enable pre-push hook (NO_CHECK=1 skips)
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cd server && npm ci && npm run check     # Worker types + node --test
```

App crate needs `gtk4` (`libgtk-4-dev`). `cargo build -p omacloud` builds the CLI alone. `NO_RESTIC=1 bin/check` skips `restic-compat.sh`. Add a rule in `bin/check-changed` for any new top-level folder, script, or cross-crate `include_str!`.

## Conventions

- Rust edition 2024; declare shared deps in root `Cargo.toml`; avoid unnecessary dependencies.
- Keep prose and comments short and explain *why*.
- **CLI contract:** every command returns `Response` or `CliError` (`output.rs`, `fail.rs`). Exit 0 on success, 1 on failure; stdout holds results only, stderr holds errors (single-line JSON when piped/`--json`). Piped stdout defaults to JSON; text scripts pass `--styled`. Secret-printing commands (`init` new account, `join-code`, `web code`, `web link`, `export`, `mcp approve`, `mcp code`, `mcp init` without `--pair-only`, `mcp pair`, `mcp token`) guard with `output::to_terminal` (stdin + stdout TTY); tests use a PTY (`script`). `watch` keeps exit codes `2` (stopped; `RestartPreventExitStatus=2` in systemd unit) and `75` (restart on upgrade/reload).
- **Secrets:** never pass via CLI args. Accept no-echo prompt (`read_secret` in `main.rs`, text+TTY only) or env vars: `OMACLOUD_RECOVERY_CODE`, `OMACLOUD_JOIN_CODE`, `OMACLOUD_SECRET_ACCESS_KEY`, `OMACLOUD_DROPBOX_REFRESH_TOKEN`, `OMACLOUD_DROPBOX_AUTH_CODE`, `OMACLOUD_GDRIVE_CLIENT_SECRET`, `OMACLOUD_GDRIVE_REFRESH_TOKEN` (plus `OMACLOUD_GDRIVE_CLIENT_ID`).
- **Worker:** TypeScript with tabs, run directly by Node (`--experimental-strip-types`), so imports require `.ts` extensions.
- **Cloudflare CLI:** use `cf` exclusively (deploys, builds, logs, secrets, D1, R2, Tunnels). Never use Wrangler as command, config, or dependency. Discover commands with `cf cli search "<query>"` and `<cmd> --help`.
- **Subtractive UI & clean copy:** cut redundant sections, duplicate CTAs or links on the same screen, restating captions, and defensive hedges across GTK4 (`omacloud-app`), `web/`, the QML bar widget (`contrib/omarchy-plugin/`), and docs.
- **Web/Worker security & caching:** ship security headers (`X-Content-Type-Options`, `Referrer-Policy`, `Permissions-Policy`, `CSP frame-ancestors`) and explicit `Cache-Control`, never trust raw `X-Forwarded-Host`/`Proto` on cached responses, and verify headless desktop + mobile renders.
- **Ship verification:** push finished work to `main`, watch GitHub Actions green (`gh run watch`), and note if locally installed `omacloud` or running `omacloud`/`omacloud-mcp` services lag `HEAD` without restarting live services.

## Gotchas

- Isolate tests with `OMACLOUD_CONFIG` and `OMACLOUD_BIN`; never touch `~/.config/omacloud` or user buckets. Use `init --repo <path> --coordinator <dir>` or `scripts/s3-sync.sh`.
- **A scratch `HOME` does not isolate Wi-Fi sync:** NetworkManager reads real system profiles, so enabling settings sync on real storage uploads this host's Wi-Fi keys. Keep settings off on real test storage.
- **Coordination CAS:** log appends must remain create-only (`DirCoordinator`: hard link; `BucketCoordinator`: `If-None-Match: *` / Dropbox add mode; `GdriveCoordinator`: pre-generated Drive file IDs). Status writes (`synced/`, `key-acks/`) must never update `changed`, or peers trigger sync storms.
- **Shell hygiene:** kill test processes with `pkill -x` or PID (never `pkill -f`); guard deletions with `rm -rf "${dir:?}"/...`.
- Deploy or release only when asked; follow [CONTRIBUTING.md](CONTRIBUTING.md#releases) (`scripts/release-ci.sh <version>`). Builds are reproducible from 0.0.4.
