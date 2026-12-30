// Pure WebAssembly ABI wrapper for crates/omacloud-web (see abi.rs).
// Shared by reader-worker.js (browser Web Worker) and Node tests.

const text = new TextEncoder();
const words = new TextDecoder();

export function createReader(wasm) {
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

	return {
		open: (password, keyFile) => void call("open", password, keyFile),
		openKey: (master) => void call("open_key", master),
		keyFingerprint: () => words.decode(call("key_fingerprint")),
		file: (stored) => json(call("file", stored)),
		addIndex: (stored) => Number(words.decode(call("add_index", stored))),
		locate: (id) => json(call("locate", id)),
		blob: (id, stored) => call("blob", id, stored),
		// Decrypt multiple blobs from a single coalesced pack Range buffer.
		blobs: (items, packBytes) =>
			items.map(({ id, offset, length }) => call("blob", id, packBytes.subarray(offset, offset + length))),
		unseal: (seed, sealed) => json(call("unseal", seed, sealed)),
		upload: (seed, endorsement, path, mtime, nonce, content) =>
			call("upload", seed, endorsement, path, String(mtime), nonce, content),
		action: (seed, endorsement, op, path, to, nonce) =>
			call("action", seed, endorsement, op, path, to || "", nonce),
		recoveryRoot: (code) => words.decode(call("recovery_root", code)),
		recoveryOpen: (code, sealedHex) => words.decode(call("recovery_open", code, sealedHex)),
	};
}

export async function instantiateReader(source) {
	const result =
		typeof Response !== "undefined" && source instanceof Response && typeof WebAssembly.instantiateStreaming === "function"
			? await WebAssembly.instantiateStreaming(source)
			: await WebAssembly.instantiate(source instanceof Response ? await source.arrayBuffer() : source);
	return createReader(result.instance.exports);
}
