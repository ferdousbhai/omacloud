// Dedicated Web Worker running omacloud_web.wasm scrypt, index parsing,
// decryption, and upload sealing off the browser UI thread.

import { instantiateReader } from "./reader-core.js";

let core = null;

function collectTransfers(value) {
	if (value instanceof Uint8Array) return [value.buffer];
	if (Array.isArray(value)) {
		const out = [];
		for (const item of value) {
			if (item instanceof Uint8Array) out.push(item.buffer);
		}
		return out;
	}
	return [];
}

self.onmessage = async ({ data }) => {
	const { id, op, args, wasm } = data;
	try {
		if (op === "init") {
			core = await instantiateReader(wasm);
			self.postMessage({ id, ok: true });
			return;
		}
		if (!core || typeof core[op] !== "function") {
			throw new Error(`Reader worker not ready for ${op}.`);
		}
		const value = core[op](...(args ?? []));
		self.postMessage({ id, ok: true, value }, collectTransfers(value));
	} catch (err) {
		self.postMessage({ id, ok: false, error: err?.message || String(err) });
	}
};
