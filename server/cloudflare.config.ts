import { bindings, defineConfig } from "cf/config";

export default defineConfig({
	worker: {
		workersDev: false,
		previewUrls: false,
		name: "omacloud",
		compatibilityDate: "2026-10-05",
		entrypoint: "src/index.ts",
		// no request logs or traces kept: the site collects nothing
		observability: {
			enabled: false,
		},
		domains: ["omacloud.computer"],
		// the browser page (public/files, put there by build-files.sh). The
		// Worker answers first, so the page gets its headers like any other.
		assets: { runWorkerFirst: true },
		env: {
			PUBLIC_URL: bindings.text("https://omacloud.computer"),
			ASSETS: bindings.assets(),
			// what the site keeps for accounts that ask (src/paid.ts): passkeys'
			// sealed notes, who subscribed and their connectors' names; and
			// Stripe's and Cloudflare's keys. Without them the pages are all
			// there is.
			DB: bindings.d1({ name: "omacloud" }),
			STRIPE_SECRET_KEY: bindings.secret(),
			STRIPE_WEBHOOK_SECRET: bindings.secret(),
			// Omacloud, in SummonGhost's Stripe account; paid.ts says the price
			STRIPE_PRODUCT: bindings.text("prod_Vi20BYhmowpUXP"),
			PASSKEY_SECRET: bindings.secret(),
			CLOUDFLARE_API_TOKEN: bindings.secret(),
			CLOUDFLARE_ACCOUNT: bindings.secret(),
			// optional: a token that may make R2 buckets and the tokens that
			// are their keys. With it, plans with storage are sold (storage.ts)
			CLOUDFLARE_STORAGE_TOKEN: bindings.secret(),
		},
	},
});
