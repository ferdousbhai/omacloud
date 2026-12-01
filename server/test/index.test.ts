import assert from "node:assert/strict";
import { test } from "node:test";

import worker from "../src/index.ts";

// The assets as Cloudflare serves them: the browser page and one of its scripts.
const assets = {
	fetch: async (req: Request) => {
		const path = new URL(req.url).pathname;
		if (path === "/files") return Response.redirect("https://omacloud.computer/files/", 307);
		if (path === "/files/") return new Response("<!doctype html>", { headers: { "content-type": "text/html; charset=utf-8" } });
		if (path === "/files/app.js") return new Response("//", { headers: { "content-type": "text/javascript" } });
		return new Response("Not found", { status: 404 });
	},
};
const env = { PUBLIC_URL: "https://omacloud.computer", ASSETS: assets } as unknown as Env;
const get = (path: string, method = "GET") =>
	worker.fetch(new Request(`https://omacloud.computer${path}`, { method }) as never, env);

test("the pages are served, and nothing else", async () => {
	for (const path of ["/privacy", "/terms", "/subscribed", "/llms.txt", "/health"]) assert.equal((await get(path)).status, 200, path);
	// search engines are told they may read it all, and where the pages are
	assert.match(await (await get("/robots.txt")).text(), /^User-agent: \*\nAllow: \/\n\nSitemap: https:\/\/omacloud\.computer\/sitemap\.xml\n$/);
	const sitemap = await (await get("/sitemap.xml")).text();
	for (const path of ["/files/", "/privacy", "/terms"]) assert.ok(sitemap.includes(`<loc>https://omacloud.computer${path}</loc>`), path);
	// the site opens on a person's files
	const home = await get("/");
	assert.equal(home.status, 302);
	assert.equal(home.headers.get("location"), "https://omacloud.computer/files/");
	// nothing is kept for anyone, passkeys included, until Stripe's keys and the database are there
	assert.equal((await get("/api/subscription")).status, 404);
	assert.equal((await get(`/subscribe/${"a".repeat(64)}`)).status, 404);
	for (const gone of ["/signin", "/s", "/connector/worker.js"]) assert.equal((await get(gone)).status, 404, gone);
	assert.equal((await get("/", "POST")).status, 404);
});

test("the HTML pages, and only they, carry the security headers", async () => {
	for (const path of ["/privacy", "/terms"]) {
		const r = await get(path);
		assert.equal(r.headers.get("x-frame-options"), "DENY", path);
		assert.equal(r.headers.get("referrer-policy"), "no-referrer", path);
		assert.match(r.headers.get("content-security-policy") ?? "", /frame-ancestors 'none'/, path);
	}
	for (const path of ["/llms.txt", "/health"]) assert.equal((await get(path)).headers.get("x-frame-options"), null, path);
});

test("/install.sh sends to the latest release's installer", async () => {
	const r = await get("/install.sh");
	assert.equal(r.status, 302);
	assert.equal(r.headers.get("location"), "https://github.com/ferdousbhai/omacloud/releases/latest/download/install.sh");
});

test("no page mentions what was dropped", async () => {
	for (const path of ["/privacy", "/terms", "/llms.txt"]) {
		const text = await (await get(path)).text();
		assert.doesNotMatch(text, /google|waitlist|quota|turnstile|credit|holder|storage network|omacloud share|gateway/i, path);
	}
});

test("Omacloud in a browser is served under a policy that loads only this site's code", async () => {
	const page = await get("/files/");
	assert.equal(page.status, 200);
	const csp = page.headers.get("content-security-policy") ?? "";
	for (const part of ["default-src 'none'", "script-src 'self' 'wasm-unsafe-eval'", "connect-src 'self' https:", "frame-ancestors 'none'"]) {
		assert.ok(csp.includes(part), part);
	}
	assert.doesNotMatch(csp, /'unsafe-inline'|'unsafe-eval'|\*/);
	assert.equal(page.headers.get("x-frame-options"), "DENY");
	assert.equal(page.headers.get("cache-control"), "no-cache");
	const script = await get("/files/app.js");
	assert.equal(script.status, 200);
	assert.equal(script.headers.get("x-content-type-options"), "nosniff");
	assert.equal((await get("/files")).status, 307);
	assert.equal((await get("/files/nothing")).status, 404);
	// only the browser page's own folder comes from the assets
	assert.equal((await get("/filesystem")).status, 404);
});

test("Cloudflare's sign-in comes back through here to the command that started it, and to nowhere else", async () => {
	const back = await get("/cloudflare/callback?code=abc&state=43121.xyz");
	assert.equal(back.status, 302);
	assert.equal(back.headers.get("location"), "http://127.0.0.1:43121/callback?code=abc&state=43121.xyz");
	for (const state of ["", "80.x", "evil.example", "99999.x", "43121x"]) assert.equal((await get(`/cloudflare/callback?code=abc&state=${state}`)).status, 400, state);
	assert.match((await get("/logo.svg")).headers.get("content-type") ?? "", /svg/);
});
