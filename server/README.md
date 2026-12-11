# omacloud.computer

A Cloudflare Worker: Omacloud in a browser at `/` (where `/files/` sends), a
page of static files that reads a person's storage from their browser; the
public pages (privacy, terms, `/subscribed`, `/llms.txt`, `/robots.txt`, `/sitemap.xml`, `/health`,
`/logo.svg`, and `/install.sh`, a redirect to the latest release's
installer); `/google/token`, a stateless pass-through for Omacloud's built-in Google Drive Desktop OAuth client (adds `GOOGLE_DRIVE_CLIENT_SECRET` and forwards to Google, keeping nothing); and what it does for accounts
that ask. It keeps no logs (observability is off) and sets no cookies. For
someone who asked for nothing it holds nothing, and no account depends on it.

`src/paid.ts` is the one place it keeps anything, in D1, for accounts that
ask, under the hash of a key their computer made. It makes each a bucket in R2 and a key to it alone, handed over once (`src/storage.ts`): 1 GB free (`FREE_BYTES`, given only with `ADDRESS_KEY` set), more by subscription (the plans are `PLANS` in `src/paid.ts`, sold only with `CLOUDFLARE_ACCOUNT` and `CLOUDFLARE_STORAGE_TOKEN` set). It keeps the bucket's name, the key's id and that key as one of the account's computers left it, sealed so only they open it (for one whose key was taken back), the account's key here sealed for its recovery code, and for a subscriber Stripe's ids and standing. A subscription that ends holding more than the free 1 GB has its bucket deleted; one holding less stays, free. A network may set up 3 free accounts a day: it keeps a keyed hash of each address (HMAC with `ADDRESS_KEY`; an IPv6 one's /64), for a day. Once a day (the cron trigger in `cloudflare.config.ts`, `daily` in `src/paid.ts`) it forgets those, measures every free bucket and takes back the keys of any holding more than three times its quota, logging what it did (seen with `cf workers tail`, as observability is off), and deletes the emptied buckets of ended subscriptions. Its tables are made, and later columns added, by the first request that needs them (`d1Store`). It needs, as secrets of the Worker:

| secret | what |
|---|---|
| `STRIPE_SECRET_KEY` | Stripe's API key, for checkout and the billing portal |
| `STRIPE_WEBHOOK_SECRET` | the signing secret of the webhook at `/api/stripe` (events `checkout.session.completed`, `customer.subscription.updated`, `customer.subscription.deleted`) |
| `CLOUDFLARE_ACCOUNT` | optional: the id of the account subscribers' buckets go in |
| `CLOUDFLARE_STORAGE_TOKEN` | optional: a token with Workers R2 Storage: Edit, API Tokens: Edit and Account Analytics: Read on that account. With it and the account, plans with storage are sold: each subscriber gets a bucket there and a key to it alone (`src/storage.ts`) |
| `ADDRESS_KEY` | optional: a random secret network addresses are hashed with to count the free accounts each sets up. With it and the storage secrets, 1 GB is free |
| `GOOGLE_DRIVE_CLIENT_SECRET` | optional: the Desktop OAuth client secret for `GOOGLE_DRIVE_CLIENT_ID` (`omacloud-510708`), used by `/google/token` so the secret never lives in the public source repository |

`./set-secret.sh NAME` sets one, asking for it with no echo. The Stripe product's id is in `cloudflare.config.ts` (`STRIPE_PRODUCT`), and the plans and their monthly prices in `src/paid.ts` (`PLANS`). Until
the required ones and the database are there, `/api/` and `/subscribe/` answer
404 and the rest of the site works as it did.

- `src/`: the Worker (`index.ts` the paths and the daily check; `pages.ts` the pages; `paid.ts`
  what it keeps for accounts, and `storage.ts` their buckets).
- `cloudflare.config.ts`: the Worker's configuration, for `cf`.
- `build-files.sh`: puts the browser page (`../web`, and the reader from
  `../crates/omacloud-web` built to WebAssembly) in `public`, which
  isn't committed. The Worker serves it with its own headers (`files` in `index.ts`).
- `deploy.sh` (`npm run deploy`): builds the page, type checks, then deploys
  with `cf`.
- `npm run check`: types and unit tests.
