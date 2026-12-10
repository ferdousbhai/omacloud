import { readFileSync } from "node:fs";
import path from "node:path";
import { cloudflare } from "@cloudflare/vite-plugin";
import { defineConfig } from "vite";

// Read the SHA-256 hash of the inlined sign-in stylesheet built by build-files.sh
// so the Worker bakes it into FILES_CSP at build time with zero runtime I/O.
let styleHash = "";
try {
	const raw = readFileSync(path.resolve(import.meta.dirname, "public/connector/style-hash.txt"), "utf8").trim();
	if (/^sha256-[A-Za-z0-9+/]+=*$/.test(raw)) styleHash = raw;
} catch {}

// `cf` builds the Worker through Cloudflare's Vite plugin. Vite copies
// public/ (built by build-files.sh) whole into the Worker's assets: the
// browser page (files/), which the Worker hands out, and the connector for
// agents (connector/), which it uploads for subscribers and serves to
// nobody, as index.ts passes only /files on. See cloudflare.config.ts.
export default defineConfig({
	plugins: [cloudflare()],
	define: {
		__STYLE_HASH__: JSON.stringify(styleHash),
	},
	build: {
		minify: true,
		sourcemap: false,
	},
});
