// Build web/ into server/public/ using Vite (already a devDependency):
// - bundles sign-in JS into one tiny content-hashed entry chunk (zero waterfall)
// - splits the post-sign-in browser (S3 client included), and the Dropbox and
//   Google Drive clients, into lazy chunks
// - inlines minified sign-in CSS, its SHA-256 hash pinned in the Worker's
//   policy (zero render-blocking CSS)
// - emits minified, content-hashed browser CSS loaded lazily by browser.js
// - fetches omacloud_web.wasm as ?v=<hash> (wasm.js), for immutable caching.

import { createHash } from "node:crypto";
import { copyFileSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { build } from "vite";

const serverDir = path.dirname(new URL(import.meta.url).pathname);
const webDir = path.resolve(serverDir, "../web");
const outDir = path.resolve(serverDir, "public");
const wasmSrc = path.resolve(process.argv[2] ?? path.resolve(serverDir, "../target/wasm32-unknown-unknown/release/omacloud_web.wasm"));

const wasmHash = createHash("sha256").update(readFileSync(wasmSrc)).digest("hex").slice(0, 8);

// Step 1: minify lazy post-sign-in CSS first so browser.js can reference its hashed path.
const cssRes = await build({
	configFile: false,
	root: webDir,
	base: "./",
	logLevel: "warn",
	build: {
		outDir,
		emptyOutDir: true,
		sourcemap: false,
		cssMinify: "lightningcss",
		rolldownOptions: {
			input: { browser: path.join(webDir, "browser.css") },
		},
	},
});
const cssOutput = (Array.isArray(cssRes) ? cssRes[0] : cssRes).output;
const browserCssAsset = cssOutput.find((o) => o.type === "asset" && o.fileName.endsWith(".css"));
if (!browserCssAsset) throw new Error("expected a built browser CSS asset");
const browserCssHref = `./${browserCssAsset.fileName}`;
// Remove the empty JS stub Rolldown emits for a pure-CSS entry.
for (const o of cssOutput) {
	if (o.type === "chunk") rmSync(path.join(outDir, o.fileName), { force: true });
}

// Step 2: build the HTML + JS app, merging tiny shared sign-in helpers into the entry chunk.
await build({
	configFile: false,
	root: webDir,
	base: "./",
	logLevel: "warn",
	plugins: [
		{
			name: "omacloud-no-preload-helper",
			enforce: "pre",
			load(id) {
				if (id === "\0vite/preload-helper.js") return "export const __vitePreload = (fn) => fn();";
			},
		},
		{
			name: "omacloud-asset-urls",
			transform(code, id) {
				if (id.endsWith("/wasm.js")) return code.replace('"omacloud_web.wasm"', JSON.stringify(`omacloud_web.wasm?v=${wasmHash}`));
				if (id.endsWith("/browser.js")) return code.replace('"browser.css"', JSON.stringify(browserCssHref));
				return null;
			},
		},
	],
	worker: {
		format: "es",
	},
	build: {
		outDir,
		emptyOutDir: false,
		sourcemap: false,
		modulePreload: false,
		target: "es2022",
		minify: true,
		cssMinify: "lightningcss",
		rolldownOptions: {
			output: {
				codeSplitting: {
					groups: [
						{
							name: "app",
							test: /(?:web\/(?:app|ambient|paste|session|wasm)\.js|preload-helper)/,
						},
					],
				},
			},
		},
	},
});

copyFileSync(wasmSrc, path.join(outDir, "omacloud_web.wasm"));
mkdirSync(path.resolve(serverDir, ".generated"), { recursive: true });
copyFileSync(wasmSrc, path.resolve(serverDir, ".generated/omacloud_web.wasm"));
copyFileSync(path.resolve(webDir, "manifest.json"), path.join(outDir, "manifest.json"));
copyFileSync(path.resolve(serverDir, "../docs/overview.png"), path.join(outDir, "overview.png"));
copyFileSync(path.resolve(serverDir, "../docs/og-card.png"), path.join(outDir, "og-card.png"));
copyFileSync(path.resolve(serverDir, "../docs/demo.mp4"), path.join(outDir, "demo.mp4"));
copyFileSync(path.resolve(serverDir, "static/_headers"), path.join(outDir, "_headers"));
copyFileSync(path.resolve(serverDir, "static/404.html"), path.join(outDir, "404.html"));

const htmlPath = path.join(outDir, "index.html");
let html = readFileSync(htmlPath, "utf8");

// Inline the tiny minified sign-in stylesheet and pin it with a SHA-256 CSP hash.
const cssMatch = html.match(/<link rel="stylesheet"[^>]*href="([^"]+)"[^>]*>/);
if (!cssMatch) throw new Error("expected a built stylesheet link in index.html");
const cssPath = path.resolve(outDir, cssMatch[1]);
const css = readFileSync(cssPath, "utf8").trim();
rmSync(cssPath);

const styleHash = `sha256-${createHash("sha256").update(css).digest("base64")}`;
html = html.replace(cssMatch[0], `<style>${css}</style>`);
html = html.replace(/<script type="module" crossorigin /g, '<script type="module" ');

// Minify HTML while keeping <style>, <script>, <code>, <pre>, <textarea> verbatim.
const kept = [];
html = html.replace(/<(style|script|code|pre|textarea)\b[^>]*>[\s\S]*?<\/\1>/gi, (m) => {
	kept.push(m);
	return `\0KEEP${kept.length - 1}\0`;
});
html = html
	.replace(/<!--[\s\S]*?-->/g, "")
	.replace(/>\s+</g, "><")
	.replace(/\s*\n\s*/g, " ")
	.trim();
html = html.replace(/\0KEEP(\d+)\0/g, (_, i) => kept[Number(i)]);

writeFileSync(htmlPath, `${html}\n`);
// for vite.config.ts, which bakes it into the Worker's policy for /;
// kept under .generated/ so it is never uploaded as a public static asset
writeFileSync(path.resolve(serverDir, ".generated/style-hash.txt"), styleHash);
