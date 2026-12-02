// omacloud.computer: Omacloud in a browser, what the site keeps for accounts that ask (paid.ts), and the public pages.

import { type Paid, d1Store, paid } from "./paid.ts";
import * as pages from "./pages.ts";
import { FILES_CSP, secureAsset, secureDocument } from "./security-headers.ts";

// Omacloud in a browser: a page of static files that reads a person's storage from
// their browser. Nothing of theirs comes here unless they ask (paid.ts: a
// passkey's sealed note, or a subscription): the Worker only hands out the page, under a policy that lets it load this site's own code and nothing else.
async function files(req: Request, env: Env): Promise<Response> {
	const response = await env.ASSETS.fetch(req);
	if (!response.headers.get("content-type")?.includes("text/html")) return secureAsset(response);
	const headers = new Headers(response.headers);
	headers.set("Content-Security-Policy", FILES_CSP);
	// the page and what it loads change together: don't keep an old page
	headers.set("Cache-Control", "no-cache");
	return secureDocument(new Response(response.body, { status: response.status, statusText: response.statusText, headers }));
}

// Omacloud's mark (contrib/omacloud.svg), for where another site shows it.
const LOGO = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 -10 64 64"><path fill="#0071e3" d="M50 44H16a14 14 0 0 1-2.6-27.8A19 19 0 0 1 50.6 14 15 15 0 0 1 50 44z"/></svg>';

// What paid.ts runs on (passkeys left with the site, and subscriptions), once
// it's all there: a deploy without Stripe's keys or the database serves the
// pages and nothing else.
function accounts(env: Env): Paid | null {
	if (!env.DB || !env.STRIPE_SECRET_KEY || !env.STRIPE_WEBHOOK_SECRET || !env.STRIPE_PRODUCT || !env.PASSKEY_SECRET || !env.CLOUDFLARE_API_TOKEN || !env.CLOUDFLARE_ACCOUNT) return null;
	return {
		store: d1Store(env.DB),
		site: env.PUBLIC_URL.replace(/\/$/, ""),
		stripeKey: env.STRIPE_SECRET_KEY,
		stripeWebhookSecret: env.STRIPE_WEBHOOK_SECRET,
		stripeProduct: env.STRIPE_PRODUCT,
		secret: env.PASSKEY_SECRET,
		cloud: {
			token: env.CLOUDFLARE_API_TOKEN,
			account: env.CLOUDFLARE_ACCOUNT,
			module: async (name) => (await env.ASSETS.fetch(new Request(`https://assets.invalid/connector/${name}`))).arrayBuffer(),
		},
		// plans with storage, once there's a token that may make buckets
		buckets: env.CLOUDFLARE_STORAGE_TOKEN ? { token: env.CLOUDFLARE_STORAGE_TOKEN, account: env.CLOUDFLARE_ACCOUNT } : undefined,
		fetch: (input, init) => fetch(input, init),
		now: () => Math.floor(Date.now() / 1000),
	};
}

export default {
	async fetch(req, env): Promise<Response> {
		const url = new URL(req.url);
		if (url.pathname.startsWith("/api/") || url.pathname.startsWith("/subscribe/")) {
			const tier = accounts(env);
			try {
				const answered = tier && (await paid(tier, req));
				if (answered) return answered;
			} catch (e) {
				// Stripe or Cloudflare said no: in their words, for the command to show
				return new Response(JSON.stringify({ error: { code: "unavailable", message: (e as Error).message } }), {
					status: 502,
					headers: { "content-type": "application/json", "cache-control": "no-store" },
				});
			}
			return new Response("Not found\n", { status: 404 });
		}
		if (req.method === "GET" || req.method === "HEAD") {
			// the site opens on what it's for: a person's files
			if (url.pathname === "/") return Response.redirect(`${url.origin}/files/`, 302);
			if (url.pathname === "/privacy") return secureDocument(pages.privacy());
			if (url.pathname === "/terms") return secureDocument(pages.terms());
			if (url.pathname === "/subscribed") return secureDocument(pages.subscribed(["100gb", "500gb"].includes(url.searchParams.get("plan") ?? "")));
			if (url.pathname === "/llms.txt") return pages.llms(env);
			if (url.pathname === "/health") return new Response("ok");
			// for search engines: everything may be read, and where the pages are
			if (url.pathname === "/robots.txt") return pages.robots(env);
			if (url.pathname === "/sitemap.xml") return pages.sitemap(env);
			if (url.pathname === "/logo.svg") return new Response(LOGO, { headers: { "content-type": "image/svg+xml", "cache-control": "public, max-age=86400" } });
			// Cloudflare sends a person back here after they allow Omacloud to
			// put a connector in their account (`omacloud agents connect`):
			// this passes them on to the command waiting on their computer,
			// whose port the `state` it made begins with. What comes along is
			// a code only that command can use (PKCE), so nothing is kept or
			// usable here.
			if (url.pathname === "/cloudflare/callback") {
				const port = Number((url.searchParams.get("state") ?? "").split(".")[0]);
				if (!Number.isInteger(port) || port < 1024 || port > 65535) return new Response("This isn't a sign-in Omacloud started.\n", { status: 400 });
				return Response.redirect(`http://127.0.0.1:${port}/callback${url.search}`, 302);
			}
			if (url.pathname === "/files" || url.pathname.startsWith("/files/")) return files(req, env);
			// the latest release's installer: what it installs it checks
			// against the signing key it pins, wherever it came from
			if (url.pathname === "/install.sh") {
				return Response.redirect("https://github.com/ferdousbhai/omacloud/releases/latest/download/install.sh", 302);
			}
		}
		return new Response("Not found\n", { status: 404 });
	},
} satisfies ExportedHandler<Env>;
