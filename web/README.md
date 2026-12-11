# Omacloud in a browser

A static page that reads an account's files straight from the person's own
storage, a bucket or Dropbox, and decrypts them in the browser. No server of
Omacloud's sees a file or a key it can open; if the person chooses, the site
keeps what a passkey sealed (`server/src/paid.ts`).

- `index.html`, `style.css`, `app.js`, `kept.js`: the sign-in screen (a code, a passkey, the install command, and under them what Omacloud is, for a newcomer and a search engine).
- `browser.js`, `browser.css`: loaded only once an account opens, laid out as iCloud is on the
  web: a home of tiles (Files, Photos, Recents, Recently
  Deleted), then a bar on top, places and the account's folders on the left,
  the open folder as icons or a list (search, sort), and a look at a file over
  it (pictures, PDFs, text, audio and video) with a download. Photos and
  Recents walk every folder of the newest version once; Recently Deleted
  compares each kept version with the next, opening only the folders that
  differ.
- `s3.js`, `dropbox.js`: listing and reading storage directly from the browser
  (lazy-loaded only for the provider in use). `gdrive.js` does the same for
  Google Drive; nothing loads it yet.
- `reader.js`: calls `omacloud_web.wasm`, built from `crates/omacloud-web`,
  which decrypts what the page fetched.

It opens with a web link (`omacloud web-link`, or Open on a Phone in the
app), which the page takes out of its address at once
([design.md](../docs/design.md#in-a-browser) says how one works), or with the
code `omacloud web-code` prints (what `omacloud export` prints works too),
which only reads.

A session opened with a web link can upload: the link carries a signing key
made for it and a member computer's endorsement of that key. The page signs
each file with the key, seals it with the repository's (`upload.rs` in the
crate), and puts it in `omacloud-inbox/` beside the repository; a computer's
daemon takes it in (`crates/omacloud-core/src/inbox.rs`,
`crates/omacloud/src/uploads.rs`). The page then watches for the version that
has it. Put Back, in Recently Deleted, sends a deleted file's last version
the same way.

An account in Dropbox works the same through `dropbox.js`, which has `s3.js`'s
few calls on Dropbox's API (Omacloud's Dropbox app has no secret, so the token a
computer holds works from a page). A web link's address is then one Dropbox
gives for the sealed file, good until the file is taken back.
The site's Worker serves it at omacloud.computer/files/ (`server/build-files.sh`
puts it in place at deploy).

Stay Signed In keeps what opened the account in this browser (`remember.js`):
encrypted under a key from a passkey where the browser can (WebAuthn's `prf`
extension), else under one the browser holds and won't export. The page leaves a
sealed note beside the repository (`omacloud-browsers/`) so the person's
computers can list the browser, and writes over it when told to forget.
A passkey made that way can open the account on other devices too, when the
person presses Use on My Other Devices: `share()` in `remember.js` leaves
what it sealed with the site (`/api/passkeys`), and `anywhere()` gets it
back for a browser that proves the passkey. Free, and never done unasked.

The bucket must allow the page's origin to read it (a CORS rule allowing `GET`
from that origin, and `PUT` to upload); nothing else about the bucket changes.

## Try it

```sh
rustup target add wasm32-unknown-unknown   # once
scripts/web-files.sh                       # a throwaway account on a stand-in S3
```

It prints an address to open and what to paste, and runs until Ctrl-C.
