import assert from "node:assert/strict";
import { test } from "node:test";

import { llms, privacy, subscribed, terms } from "../src/pages.ts";

test("llms.txt follows llmstxt.org: a title, a summary, and sections of absolute links", async () => {
	const res = llms({ PUBLIC_URL: "https://omacloud.computer/" } as unknown as Env);
	assert.match(res.headers.get("content-type") ?? "", /^text\/plain/);
	const text = await res.text();
	const lines = text.split("\n");
	assert.equal(lines[0], "# Omacloud");
	assert.match(text, /^> /m);
	assert.match(text, /^## Docs$/m);
	assert.match(text, /^- \[Privacy\]\(https:\/\/omacloud\.computer\/privacy\): /m);
	assert.match(text, /omacloud mcp/);
	for (const [, href] of text.matchAll(/^- \[[^\]]+\]\(([^)]+)\)/gm)) assert.match(href, /^https:\/\//);
	assert.doesNotMatch(text, /computer\/\/privacy/);
});

test("public HTML pages emit canonical, Open Graph, and explicit Twitter card metadata", async () => {
	const env = { PUBLIC_URL: "https://omacloud.computer/" } as unknown as Env;
	for (const [path, res, noindex] of [
		["/privacy", privacy(env), false],
		["/terms", terms(env), false],
		["/subscribed", subscribed(env), true],
	] as const) {
		const html = await res.text();
		assert.ok(html.includes(`<link rel="canonical" href="https://omacloud.computer${path}">`), path);
		assert.ok(html.includes('<meta property="og:type" content="website">'), path);
		assert.ok(html.includes('<meta property="og:site_name" content="Omacloud">'), path);
		assert.ok(html.includes(`<meta property="og:url" content="https://omacloud.computer${path}">`), path);
		assert.ok(html.includes('<meta property="og:image" content="https://omacloud.computer/og-card.png">'), path);
		assert.ok(html.includes('<meta property="og:image:type" content="image/png">'), path);
		assert.ok(html.includes('<meta property="og:image:width" content="1200">'), path);
		assert.ok(html.includes('<meta property="og:image:height" content="630">'), path);
		assert.ok(html.includes('<meta property="og:image:alt" content="'), path);
		assert.ok(html.includes('<meta name="twitter:card" content="summary_large_image">'), path);
		assert.ok(html.includes('<meta name="twitter:title" content="'), path);
		assert.ok(html.includes('<meta name="twitter:description" content="'), path);
		assert.ok(html.includes('<meta name="twitter:image" content="https://omacloud.computer/og-card.png">'), path);
		assert.ok(html.includes('<meta name="twitter:image:alt" content="'), path);
		assert.equal(html.includes('<meta name="robots" content="noindex">'), noindex, path);
	}
});
