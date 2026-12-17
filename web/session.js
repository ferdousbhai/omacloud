// Opt-in PIN-wrapped session persistence for mobile & browser reloads.
// Credentials are NEVER stored in plaintext: the session bundle is encrypted
// with AES-256-GCM under a key derived from the user's chosen PIN via
// PBKDF2-SHA256 (310,000 iterations) with a fresh random salt and IV.

const STORAGE_KEY = "omacloud.vault.v1";
const ITERATIONS = 310_000;
const encoder = new TextEncoder();
const decoder = new TextDecoder();

const toB64 = (bytes) => {
	let bin = "";
	for (const b of bytes) bin += String.fromCharCode(b);
	return btoa(bin);
};
const fromB64 = (b64) => Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));

async function deriveKey(pin, salt) {
	const base = await crypto.subtle.importKey("raw", encoder.encode(pin), "PBKDF2", false, ["deriveKey"]);
	return crypto.subtle.deriveKey(
		{ name: "PBKDF2", salt, iterations: ITERATIONS, hash: "SHA-256" },
		base,
		{ name: "AES-GCM", length: 256 },
		false,
		["encrypt", "decrypt"],
	);
}

export function serializeSession(found, upload) {
	const clean = { ...found };
	delete clean.upload;
	const serializedUpload = upload
		? { inbox: upload.inbox, endorsement: upload.endorsement, seedB64: toB64(upload.seed) }
		: null;
	return { found: clean, upload: serializedUpload };
}

export function deserializeSession(payload) {
	const found = payload?.found && typeof payload.found === "object" ? payload.found : null;
	if (!found) return null;
	const u = payload.upload;
	const upload =
		u && typeof u.inbox === "string" && typeof u.endorsement === "string" && typeof u.seedB64 === "string"
			? { inbox: u.inbox, endorsement: u.endorsement, seed: fromB64(u.seedB64) }
			: null;
	return { found, upload };
}

export async function wrapWithPin(pin, payload) {
	if (typeof pin !== "string" || pin.length < 4) throw new Error("Choose a PIN of at least 4 characters.");
	const salt = crypto.getRandomValues(new Uint8Array(16));
	const iv = crypto.getRandomValues(new Uint8Array(12));
	const key = await deriveKey(pin, salt);
	const cipher = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, key, encoder.encode(JSON.stringify(payload)));
	return JSON.stringify({ v: 1, iter: ITERATIONS, salt: toB64(salt), iv: toB64(iv), data: toB64(new Uint8Array(cipher)) });
}

export async function unwrapWithPin(pin, wrapped) {
	let parsed;
	try {
		parsed = JSON.parse(wrapped);
	} catch {
		throw new Error("Saved session is damaged.");
	}
	if (parsed?.v !== 1 || typeof parsed.salt !== "string" || typeof parsed.iv !== "string" || typeof parsed.data !== "string") {
		throw new Error("Saved session is damaged.");
	}
	const key = await deriveKey(pin, fromB64(parsed.salt));
	try {
		const plain = await crypto.subtle.decrypt({ name: "AES-GCM", iv: fromB64(parsed.iv) }, key, fromB64(parsed.data));
		return JSON.parse(decoder.decode(plain));
	} catch {
		throw new Error("Wrong PIN.");
	}
}

export function hasSavedSession(store = globalThis.localStorage) {
	try {
		return Boolean(store?.getItem(STORAGE_KEY));
	} catch {
		return false;
	}
}

export async function saveSessionWithPin(pin, found, upload, store = globalThis.localStorage) {
	const wrapped = await wrapWithPin(pin, serializeSession(found, upload));
	store.setItem(STORAGE_KEY, wrapped);
}

export async function unlockSessionWithPin(pin, store = globalThis.localStorage) {
	const wrapped = store?.getItem(STORAGE_KEY);
	if (!wrapped) throw new Error("No saved session on this device.");
	const session = deserializeSession(await unwrapWithPin(pin, wrapped));
	if (!session) throw new Error("Saved session is damaged.");
	return session;
}

export function clearSavedSession(store = globalThis.localStorage) {
	try {
		store?.removeItem(STORAGE_KEY);
	} catch {}
}
