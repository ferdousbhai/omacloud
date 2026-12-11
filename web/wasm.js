// The reader's WebAssembly (reader.js), fetched from the first sign that
// someone is opening their files (app.js), so that it comes in while the
// file browser does. Small, as it's in the sign-in screen's own script.

const WASM = "omacloud_web.wasm";
let early;

// start fetching it, once
export const prefetch = () => void (early ??= fetch(WASM).catch(() => null));

// the response started early, else a new one: each is read only once
export function response() {
	const started = early;
	early = undefined;
	return started ? started.then((r) => r ?? fetch(WASM)) : fetch(WASM);
}
