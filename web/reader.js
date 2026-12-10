// The decrypting half, compiled from crates/omacloud-web: bytes go in, the
// answer comes back as a length, a status byte and the content (see abi.rs).

const text = new TextEncoder();
const words = new TextDecoder();
let wasm;
let loading;

export async function load(url) {
	if (wasm) return;
	loading ??= WebAssembly.instantiateStreaming(fetch(url))
		.then((r) => (wasm = r.instance.exports))
		.catch((e) => {
			loading = null;
			throw e;
		});
	await loading;
}
// the same from a module already at hand, where there's no address to fetch
// (a Worker imports it)
export async function loadModule(module) {
	if (wasm) return;
	loading ??= WebAssembly.instantiate(module)
		.then((r) => (wasm = r.exports))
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
// open with the repository's master key itself (JSON), skipping the password
export const openKey = (masterKey) => void call("open_key", masterKey);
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
// sealed with the repository's key, for the account's computers to read
export const seal = (nonce, plain) => call("seal", nonce, plain);
