// Minimal IndexedDB check for a remembered account on this device.
// Kept separate from remember.js so the sign-in screen loads no WebAuthn/crypto code upfront.

const DB = "omacloud";
const STORE = "kept";
export const RECORD = "account";

function database() {
	return new Promise((resolve, reject) => {
		const request = indexedDB.open(DB, 1);
		request.onupgradeneeded = () => request.result.createObjectStore(STORE);
		request.onsuccess = () => resolve(request.result);
		request.onerror = () => reject(request.error);
	});
}

export async function store(mode, work) {
	const db = await database();
	try {
		return await new Promise((resolve, reject) => {
			const tx = db.transaction(STORE, mode);
			const request = work(tx.objectStore(STORE));
			tx.oncomplete = () => resolve(request?.result);
			tx.onerror = tx.onabort = () => reject(tx.error);
		});
	} finally {
		db.close();
	}
}

// Whether this browser can keep anything at all.
export const able = () => typeof indexedDB !== "undefined" && !!globalThis.crypto?.subtle;

// Whether this browser can sign in with a passkey kept at this site.
export const anywhereAble = () => !!globalThis.PublicKeyCredential && !!globalThis.crypto?.subtle;

// What's kept here, without opening it: `null`, or its id, lock type, name, and sharing flags.
export async function kept() {
	if (!able()) return null;
	try {
		const record = await store("readonly", (s) => s.get(RECORD));
		if (!record) return null;
		return { id: record.id, lock: record.lock, name: record.name, anywhere: !!record.anywhere, shareable: !!record.publicKey && !record.anywhere };
	} catch {
		return null;
	}
}
