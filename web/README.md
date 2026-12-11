# Omacloud in a browser

A static page that reads an account's files straight from the person's own
storage, a bucket, Dropbox or Google Drive, and decrypts them in the browser.
No server of Omacloud's sees a file or a key. Nothing stays signed in: closing
the tab, or Lock, leaves nothing of the account in the browser.

- `index.html`, `style.css`, `app.js`: the sign-in screen (a code, the install command, and under them what Omacloud is, for a newcomer and a search engine).
- `browser.js`, `browser.css`: loaded only once an account opens, laid out as iCloud is on the
  web: a home of tiles (Files, Photos, Recents), then a bar on top, places
  and the account's folders on the left, the open folder as icons or a list
  (search, sort), and a look at a file over it (pictures, PDFs, text, audio
  and video) with a download. Photos and Recents walk every folder of the
  newest version once. It opens on the newest version's index file while the
  others come in: a folder waits only for the one that lists it.
- `s3.js`, `dropbox.js`, `gdrive.js`: listing and reading storage directly
  from the browser (`s3.js` comes with `browser.js`; the others load only for
  an account in Dropbox or Google Drive).
- `reader.js`: calls `omacloud_web.wasm`, built from `crates/omacloud-web`,
  which decrypts what the page fetched. `wasm.js` starts fetching it as soon
  as someone starts to sign in, beside `browser.js`.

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
has it.

An account in Dropbox works the same through `dropbox.js`, which has `s3.js`'s
few calls on Dropbox's API (Omacloud's Dropbox app has no secret, so the token a
computer holds works from a page). A web link's address is then one Dropbox
gives for the sealed file, good until the file is taken back.

An account in Google Drive opens with its web code, through `gdrive.js`, to
read. Omacloud's own Google client renews its token at the site's
`/google/token`, which adds the client's secret, as it does for a computer; a
client of the person's own has its secret in the code. Google Drive gives no
address a browser reads without signing in, so it has no web link, and its
computers look in no inbox there, so the page doesn't upload to it.

The site's Worker serves it at omacloud.computer (`server/build-files.sh`
puts it in place at deploy).

The bucket must allow the page's origin to read it (a CORS rule allowing `GET`
from that origin, and `PUT` to upload); nothing else about the bucket changes.

## Try it

```sh
rustup target add wasm32-unknown-unknown   # once
scripts/web-files.sh                       # a throwaway account on a stand-in S3
```

It prints an address to open and what to paste, and runs until Ctrl-C.
