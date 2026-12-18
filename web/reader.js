// Async RPC bridge to the omacloud_web.wasm Web Worker (reader-worker.js),
// keeping scrypt key derivation, index parsing, decryption, and upload sealing
// off the browser UI thread. Falls back in-thread if Web Workers are unavailable.

import { instantiateReader } from "./reader-core.js";
import { response } from "./wasm.js";

function ownedBuffer(value) {
	if (value instanceof Uint8Array && value.byteOffset === 0 && value.byteLength === value.buffer.byteLength) {
		return [value.buffer];
	}
	return [];
}

// Generic request/response RPC client over a Worker-like MessagePort (exported for tests).
export function createWorkerBridge(worker) {
	let nextId = 1;
	const pending = new Map();
	let dead = null;

	const failAll = (err) => {
		dead = err;
		for (const [, entry] of pending) entry.reject(err);
		pending.clear();
	};

	worker.onmessage = ({ data }) => {
		const entry = pending.get(data.id);
		if (!entry) return;
		pending.delete(data.id);
		if (data.ok) entry.resolve(data.value);
		else entry.reject(new Error(data.error || "Reader worker error."));
	};
	worker.onerror = (event) => {
		failAll(new Error(event?.message || "Reader worker failed."));
	};

	const send = (msg, transfer = []) => {
		if (dead) return Promise.reject(dead);
		const id = nextId++;
		return new Promise((resolve, reject) => {
			pending.set(id, { resolve, reject });
			try {
				worker.postMessage({ ...msg, id }, transfer);
			} catch (err) {
				pending.delete(id);
				reject(err);
			}
		});
	};

	return {
		init: (wasmBytes) => send({ op: "init", wasm: wasmBytes }, wasmBytes instanceof ArrayBuffer ? [wasmBytes] : ownedBuffer(wasmBytes)),
		call: (op, args, transfer = []) => send({ op, args }, transfer),
		terminate: () => {
			failAll(new Error("Reader worker terminated."));
			worker.terminate?.();
		},
	};
}

let bridge = null;
let fallback = null;
let loading = null;

export async function load() {
	if (bridge || fallback) return;
	loading ??= (async () => {
		const res = await response();
		if (typeof Worker === "function") {
			let client = null;
			try {
				const worker = new Worker(new URL("./reader-worker.js", import.meta.url), { type: "module" });
				client = createWorkerBridge(worker);
				const buf = await res.arrayBuffer();
				await client.init(buf);
				bridge = client;
				return;
			} catch {
				client?.terminate();
				// Fall through to in-thread WASM if Worker construction is blocked.
				const fresh = await response();
				fallback = await instantiateReader(fresh);
				return;
			}
		}
		fallback = await instantiateReader(res);
	})().catch((err) => {
		loading = null;
		throw err;
	});
	await loading;
}

function invoke(op, args, transfer = []) {
	if (bridge) return bridge.call(op, args, transfer);
	if (fallback) return Promise.resolve().then(() => fallback[op](...args));
	return Promise.reject(new Error("Reader not loaded."));
}

// open with the repository's password and a key file; throws when it's wrong
export const open = (password, keyFile) => invoke("open", [password, keyFile], ownedBuffer(keyFile));
// open with the repository's master key (its JSON), as a web code carries it
export const openKey = (master) => invoke("openKey", [master]);
// the JSON of a config or snapshot file, as stored
export const file = (stored) => invoke("file", [stored], ownedBuffer(stored));
// take in an index file; how many blobs it lists
export const addIndex = (stored) => invoke("addIndex", [stored], ownedBuffer(stored));
// where a blob is: { pack, offset, length }
export const locate = (id) => invoke("locate", [id]);
// a blob's content from its bytes in the pack, checked against its id
export const blob = (id, stored) => invoke("blob", [id, stored], ownedBuffer(stored));
// decrypt a batch of blobs from one coalesced pack Range buffer
export const blobs = (items, packBytes) => invoke("blobs", [items, packBytes], ownedBuffer(packBytes));
// what a web link's computer left in the bucket, opened with the link's seed
export const unseal = (seed, sealed) => invoke("unseal", [seed, sealed], ownedBuffer(sealed));
// a file for the account's inbox, signed with the session's key and sealed
// with the repository's (see crates/omacloud-web/src/upload.rs)
export const upload = (seed, endorsement, path, mtime, nonce, content) =>
	invoke("upload", [seed, endorsement, path, mtime, nonce, content], ownedBuffer(content));
// a signed file-management action (`delete`, `rename`, `mkdir`) for the inbox
export const action = (seed, endorsement, op, path, to, nonce) =>
	invoke("action", [seed, endorsement, op, path, to || "", nonce]);
// account root public key (64 hex chars) derived from a 28-char recovery code
export const recoveryRoot = (code) => invoke("recoveryRoot", [code]);
// unseal a hex crypto_box sealed to the recovery code's account root
export const recoveryOpen = (code, sealedHex) => invoke("recoveryOpen", [code, sealedHex]);
