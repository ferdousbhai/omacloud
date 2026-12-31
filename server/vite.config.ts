import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { cloudflare } from "@cloudflare/vite-plugin";
import { defineConfig } from "vite";

// Read the SHA-256 hash of the inlined sign-in stylesheet built by build-files.sh
// so the Worker bakes it into the page's policy at build time with zero runtime I/O.
let styleHash = "";
try {
	const raw = readFileSync(path.resolve(import.meta.dirname, ".generated/style-hash.txt"), "utf8").trim();
	if (/^sha256-[A-Za-z0-9+/]+=*$/.test(raw)) styleHash = raw;
} catch {}

const generatedWasm = path.resolve(import.meta.dirname, ".generated/omacloud_web.wasm");
const wasmStub = path.resolve(import.meta.dirname, "src/wasm.ts");

// `cf` builds the Worker through Cloudflare's Vite plugin. Vite copies
// public/ (built by build-files.sh) whole into the Worker's assets: the
// browser page, which the Worker hands out at / with what it loads, and
// nothing else, as index.ts passes only those on. See cloudflare.config.ts.
export default defineConfig({
	plugins: [
		{
			name: "omacloud-worker-wasm",
			enforce: "pre",
			load(id) {
				if (path.resolve(id.split("?")[0]) === wasmStub && existsSync(generatedWasm)) {
					return `import mod from ${JSON.stringify(generatedWasm)};\nexport const WASM_MODULE = mod;\n`;
				}
				return null;
			},
		},
		cloudflare(),
	],
	define: {
		__STYLE_HASH__: JSON.stringify(styleHash),
	},
	build: {
		minify: true,
		sourcemap: false,
	},
});
