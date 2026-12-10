// Build web/ into server/public/files/ using Vite (already a devDependency):
// - bundles sign-in JS into one tiny content-hashed entry chunk (zero waterfall)
// - splits the post-sign-in browser, S3, and Dropbox clients into lazy chunks
// - inlines minified sign-in CSS with a SHA-256 CSP hash (zero render-blocking CSS)
// - emits minified, content-hashed browser CSS loaded lazily by browser.js
// - keeps omacloud_web.wasm at /files/omacloud_web.wasm for the CLI while
//   versioning browser fetches with ?v=<hash> for immutable caching.

import { createHash } from "node:crypto";
import { copyFileSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { build } from "vite";

const serverDir = path.dirname(new URL(import.meta.url).pathname);
const webDir = path.resolve(serverDir, "../web");
const outDir = path.resolve(serverDir, "public/files");
const connectorDir = path.resolve(serverDir, "public/connector");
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
				if (!id.endsWith("browser.js")) return null;
				return code
					.replace('"omacloud_web.wasm"', JSON.stringify(`omacloud_web.wasm?v=${wasmHash}`))
					.replace('"browser.css"', JSON.stringify(browserCssHref));
			},
		},
	],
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
							test: /(?:web\/(?:app|paste|kept)\.js|preload-helper)/,
						},
					],
				},
			},
		},
	},
});

copyFileSync(wasmSrc, path.join(outDir, "omacloud_web.wasm"));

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
html = html.replace(/style-src 'self'/, `style-src 'self' '${styleHash}'`);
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
mkdirSync(connectorDir, { recursive: true });
writeFileSync(path.join(connectorDir, "style-hash.txt"), styleHash);
