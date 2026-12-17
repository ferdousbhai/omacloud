// The decrypting half, compiled from crates/omacloud-web: bytes go in, the
// answer comes back as a length, a status byte and the content (see abi.rs).

import { response } from "./wasm.js";

const text = new TextEncoder();
const words = new TextDecoder();
let wasm;
let loading;

export async function load() {
	if (wasm) return;
	loading ??= WebAssembly.instantiateStreaming(response())
		.then((r) => (wasm = r.instance.exports))
		.catch((e) => {
			loading = null;
			throw e;
		});
	await loading;
}

function call(name, ...args) {
	const given = [];
	let answer = 0;
	try {
		for (const arg of args) {
			const bytes = typeof arg === "string" ? text.encode(arg) : arg;
			const at = wasm.alloc(bytes.length) >>> 0;
			new Uint8Array(wasm.memory.buffer).set(bytes, at);
			given.push([at, bytes.length]);
		}
		answer = wasm[name](...given.flat()) >>> 0;
	} finally {
		for (const [at, length] of given) wasm.dealloc(at, length);
	}
	// memory may have grown during the call: look at it afresh
	const memory = new Uint8Array(wasm.memory.buffer);
	const length = new DataView(wasm.memory.buffer).getUint32(answer, true);
	let content;
	let failed;
	try {
		failed = memory[answer + 4];
		content = memory.slice(answer + 5, answer + 5 + length);
	} finally {
		wasm.dealloc(answer, length + 5);
	}
	if (failed) throw new Error(words.decode(content));
	return content;
}

const json = (bytes) => JSON.parse(words.decode(bytes));

// open with the repository's password and a key file; throws when it's wrong
export const open = (password, keyFile) => void call("open", password, keyFile);
// open with the repository's master key (its JSON), as a web code carries it
export const openKey = (master) => void call("open_key", master);
// the JSON of a config or snapshot file, as stored
export const file = (stored) => json(call("file", stored));
// take in an index file; how many blobs it lists
export const addIndex = (stored) => Number(words.decode(call("add_index", stored)));
// where a blob is: { pack, offset, length }
export const locate = (id) => json(call("locate", id));
// a blob's content from its bytes in the pack, checked against its id
export const blob = (id, stored) => call("blob", id, stored);
// what a web link's computer left in the bucket, opened with the link's seed
export const unseal = (seed, sealed) => json(call("unseal", seed, sealed));
// a file for the account's inbox, signed with the session's key and sealed
// with the repository's (see crates/omacloud-web/src/upload.rs)
export const upload = (seed, endorsement, path, mtime, nonce, content) =>
	call("upload", seed, endorsement, path, String(mtime), nonce, content);
// a signed file-management action (`delete`, `rename`, `mkdir`) for the inbox
export const action = (seed, endorsement, op, path, to, nonce) =>
	call("action", seed, endorsement, op, path, to || "", nonce);
// account root public key (64 hex chars) derived from a 28-char recovery code
export const recoveryRoot = (code) => words.decode(call("recovery_root", code));
// unseal a hex crypto_box sealed to the recovery code's account root
export const recoveryOpen = (code, sealedHex) => words.decode(call("recovery_open", code, sealedHex));
