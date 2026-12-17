// What signs a person in, taken apart: where the bucket is, its key, and
// the repository's key or password. Either the one-line code `omacloud
// web-code` prints (the key), or what `omacloud export` prints for restic
// (the password). A terminal wraps long lines, and copying from one can
// break a line anywhere, in the middle of a name, a key or the address. So
// nothing here counts on where the lines end.

// `text` with any whitespace allowed between its characters, as a pattern.
const loose = (text) =>
	text
		.split("")
		.map((c) => c.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"))
		.join("\\s*");

export const bytesOf = (base64url) => Uint8Array.from(atob(base64url.replace(/-/g, "+").replace(/_/g, "/")), (c) => c.charCodeAt(0));

function allowedOrigin(raw) {
	const url = new URL(raw);
	const here = ["127.0.0.1", "localhost", "[::1]"].includes(url.hostname);
	if (url.protocol !== "https:" && !(url.protocol === "http:" && here)) return null;
	return url.host ? url : null;
}

// What a web code says, as the page uses it: { endpoint, bucket, root,
// region, key, secret, master }, for an account in Dropbox { dropbox:
// { appKey, refreshToken, root }, master }, or in Google Drive { gdrive:
// { clientId, clientSecret, refreshToken, root, tokenUrl, apiUrl }, master };
// null if it names none of them.
// `master` is the repository's key, as JSON; a code made before codes
// carried it has the repository's `password` instead.
export function account(said) {
	try {
		const text = (name) => (typeof said[name] === "string" ? said[name] : "");
		const parsedUpload = uploadKey(said.upload);
		// what only some codes hold: a link's upload key, and the repository's key
		const extra = {
			...(parsedUpload ? { upload: parsedUpload } : {}),
			...(said.master && typeof said.master === "object" ? { master: JSON.stringify(said.master) } : {}),
		};
		// an account in Dropbox: the token in place of a bucket and its key
		const box = said.dropbox;
		if (typeof box?.refresh_token === "string" && box.refresh_token && typeof box.app_key === "string") {
			const dropbox = { appKey: box.app_key, refreshToken: box.refresh_token, root: typeof box.root === "string" ? box.root : "" };
			return { dropbox, password: text("password"), ...extra };
		}
		// an account in Google Drive: an OAuth client and its token; where the
		// token is renewed and the API is, if not Google's (a client of
		// Omacloud's own renews at the site, which holds its secret)
		const drive = said.gdrive;
		if (typeof drive?.refresh_token === "string" && drive.refresh_token && typeof drive.client_id === "string" && drive.client_id) {
			const field = (name) => (typeof drive[name] === "string" ? drive[name] : "");
			const address = (name) => (field(name) ? allowedOrigin(field(name))?.href : undefined);
			const gdrive = {
				clientId: drive.client_id,
				clientSecret: field("client_secret"),
				refreshToken: drive.refresh_token,
				root: field("root"),
				tokenUrl: address("token_url"),
				apiUrl: address("api_url"),
			};
			// an address the page wouldn't send to is no Google Drive
			if ((field("token_url") && !gdrive.tokenUrl) || (field("api_url") && !gdrive.apiUrl)) return null;
			return { gdrive, password: text("password"), ...extra };
		}
		const endpoint = allowedOrigin(text("endpoint"));
		if (!text("bucket") || !endpoint) return null;
		return {
			endpoint: endpoint.origin,
			bucket: text("bucket"),
			root: text("root"),
			region: text("region") || "auto",
			key: text("key"),
			secret: text("secret"),
			password: text("password"),
			...extra,
		};
	} catch {
		return null;
	}
}

// What lets the page upload, when a web link brought it: the inbox's folder
// in the bucket, the session's signing key, and a computer's word for it.
function uploadKey(said) {
	try {
		if (
			typeof said?.inbox !== "string" ||
			!said.inbox ||
			!said.endorsement ||
			typeof said.endorsement !== "object" ||
			Array.isArray(said.endorsement)
		) {
			return null;
		}
		const seed = bytesOf(said.seed);
		if (seed.length !== 32) return null;
		return { inbox: said.inbox.replace(/^\/+|\/+$/g, ""), seed, endorsement: JSON.stringify(said.endorsement) };
	} catch {
		return null;
	}
}

// `omacloud-web-` and base64url of that JSON.
function webCode(words) {
	const code = words.replace(/\s+/g, "").match(/omacloud-web-([A-Za-z0-9_-]+)/)?.[1];
	if (!code) return null;
	try {
		return account(JSON.parse(new TextDecoder().decode(bytesOf(code))));
	} catch {
		return null;
	}
}

// What `omacloud web-link` put after the page's `#`: the seed, and the
// address in the person's bucket where the web code waits, sealed under
// it, both in base64url. { seed, address }, or null if that isn't what's there.
export function linked(hash) {
	const found = hash.match(/^#link=([A-Za-z0-9_-]{43})\.([A-Za-z0-9_-]+)$/);
	if (!found) return null;
	try {
		const address = new URL(new TextDecoder().decode(bytesOf(found[2])));
		// a bucket is reached over https; plain http only on this computer, for trying it
		const here = ["127.0.0.1", "localhost"].includes(address.hostname);
		if (address.protocol !== "https:" && !(address.protocol === "http:" && here)) return null;
		return { seed: bytesOf(found[1]), address: address.href };
	} catch {
		return null;
	}
}

// A 28-character Omacloud recovery code (e.g. K7QM-2XDP-9TTW-H3CA-VN5R-8LGE-4YZB):
// normalized to lowercase alphanumerics if it looks solely like a recovery code, else null.
export function recoveryCode(words) {
	const trimmed = String(words || "").trim();
	if (!trimmed || /omacloud-web-|:\/\/|\s*=\s*/i.test(trimmed)) return null;
	if (!/^[A-Za-z0-9\s-]+$/.test(trimmed)) return null;
	const norm = trimmed.replace(/[\s-]+/g, "").toLowerCase();
	return norm.length === 28 ? norm : null;
}

export function pasted(words) {
	const fromCode = webCode(words);
	if (fromCode) return fromCode;
	// the value after NAME=, without the breaks a copy put in it: in single
	// quotes, or bare up to the next space, as export leaves a plain one
	const value = (name) => {
		const found = words.match(new RegExp(`${loose(name)}\\s*=\\s*(?:'([^']*)'|([^ \\t'\\\\]+))`));
		return (found?.[1] ?? found?.[2])?.replace(/\s+/g, "");
	};
	// the address runs from "-r s3:" to "restore"
	const repo = words.match(new RegExp(`-r\\s+${loose("s3:")}([\\s\\S]*?)\\s+${loose("restore")}`))?.[1].replace(/[\s\\]+/g, "");
	if (!repo) return null;
	let url;
	try {
		url = new URL(repo);
	} catch {
		return null;
	}
	const [bucket, ...root] = url.pathname.split("/").filter(Boolean);
	if (!bucket) return null;
	return {
		endpoint: url.origin,
		bucket,
		root: root.join("/"),
		region: value("AWS_DEFAULT_REGION") || "auto",
		key: value("AWS_ACCESS_KEY_ID") || "",
		secret: value("AWS_SECRET_ACCESS_KEY") || "",
		password: value("RESTIC_PASSWORD") || "",
	};
}
