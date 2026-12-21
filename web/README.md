# Omacloud in a browser

Static PWA served at `omacloud.computer` (`server/build-files.sh`). Fetches encrypted objects straight from S3, Dropbox, or Google Drive and decrypts them client-side in WebAssembly. No server sees keys or files; Lock or closing the tab clears tab memory (optional **Remember with PIN** stores credentials locally encrypted with PBKDF2 + AES-GCM until Sign Out / Forget).

## Files

- `index.html`, `manifest.json`, `style.css`, `app.js`, `paste.js`: landing page, installable PWA manifest, the **Open files** sheet (`<dialog id="unlock">`, which also comes up by itself with any status or error), and code parsing.
- `ambient.js`: the landing page's cloud, a halftone of glyphs on a canvas. Redraws only the marks that change, stands still under `prefers-reduced-motion`, and stops when the vault opens.
- `browser.js`, `vault.js`, `virtual.js`, `session.js`, `zip.js`, `browser.css`: lazy-loaded post-unlock UI (Files, Photos, Recents, Recently Deleted, 30-day version history, cross-folder search, multi-select ZIP download, uploads and folder/file actions), virtualized item list/grid math, PIN-encrypted session storage, and pure snapshot/place/Range helpers. Opens on the newest snapshot index first while remaining indexes load in the background.
- `s3.js`, `dropbox.js`, `gdrive.js`, `bounded.js`: direct storage clients (`dropbox.js` and `gdrive.js` load on demand) with streaming per-response and aggregate byte limits.
- `reader.js`, `reader-worker.js`, `reader-core.js`, `wasm.js`: preloads and drives `omacloud_web.wasm` built from `crates/omacloud-web` inside a dedicated Web Worker so scrypt and crypto never block the UI thread.

## Access modes and providers

- **Web link (`omacloud web-link` / Open on a Phone):** stripped from the URL fragment on load ([docs/design.md](../docs/design.md#in-a-browser)). Carries a member-endorsed 12h session key so the page can sign, seal (`upload.rs`), and drop uploads into `omacloud-inbox/`; a running computer daemon ingests them (`crates/omacloud-core/src/inbox.rs`, `crates/omacloud/src/uploads.rs`) and the page watches for the resulting snapshot.
- **Web code (`omacloud web-code` or `omacloud export` password):** read-only.
- **S3 buckets:** require a CORS rule allowing `GET` (plus `PUT` for uploads) from the page's origin ([docs/providers.md](../docs/providers.md#reading-in-a-browser)).
- **Dropbox:** uses Omacloud's secretless app key and Dropbox temp links; supports web links and uploads with no extra setup.
- **Google Drive:** `web-code` read-only via `gdrive.js`. Built-in client refreshes tokens via `/google/token`; BYO clients carry their own secret. No web links or uploads.

## Local test

```sh
rustup target add wasm32-unknown-unknown   # once
scripts/web-files.sh                       # throwaway account on fake-s3.py with daemon; prints code & link
```
