// Post-sign-in file browser for Omacloud in a browser, lazy-loaded by app.js.
// Reads files straight from the person's own storage and decrypts them here;
// credentials stay in memory only unless the user opts into a PIN-encrypted session.

import {
	ByteBudget,
	MAX_INDEX_BYTES,
	MAX_INDEX_TOTAL_BYTES,
	MAX_KEY_BYTES,
	MAX_LINK_BYTES,
	MAX_META_BYTES,
	MAX_TREE_BYTES,
	cancelBody,
	readResponseBytes,
	readResponseJson,
} from "./bounded.js";
import { account } from "./paste.js";
import * as reader from "./reader.js";
import { Bucket } from "./s3.js";
import { clearSavedSession, hasSavedSession, saveSessionWithPin } from "./session.js";
import {
	allSnapshots,
	coalesceRanges,
	each,
	ending,
	fileVersions,
	kindOf,
	newestSnapshot,
	placeFiles,
	recentlyDeleted,
	ts,
} from "./vault.js";
import { gridLayout, scrollTopForIndex, virtualWindow } from "./virtual.js";
import { buildZip } from "./zip.js";

const BROWSER_CSS_URL = "browser.css";
const cssReady = new Promise((resolve) => {
	const link = document.createElement("link");
	link.rel = "stylesheet";
	link.href = BROWSER_CSS_URL;
	link.onload = link.onerror = resolve;
	document.head.append(link);
});
const $ = (id) => document.getElementById(id);
const say = (words) => ($("status").textContent = words);

function el(tag, props = {}, ...children) {
	const node = Object.assign(document.createElement(tag), props);
	node.append(...children);
	return node;
}

// our own drawings, so nothing is fetched for them
const FOLDER =
	'<svg viewBox="0 0 64 64" aria-hidden="true"><path class="folder-back" d="M6 14a4 4 0 0 1 4-4h14l6 6h24a4 4 0 0 1 4 4v6H6z"/><path class="folder-front" d="M6 22h52v26a4 4 0 0 1-4 4H10a4 4 0 0 1-4-4z"/></svg>';
const folderTpl = document.createElement("template");
folderTpl.innerHTML = FOLDER;
const sheetTpl = document.createElement("template");
sheetTpl.innerHTML =
	'<svg viewBox="0 0 64 64" aria-hidden="true"><path class="sheet" d="M16 6h22l12 12v36a4 4 0 0 1-4 4H16a4 4 0 0 1-4-4V10a4 4 0 0 1 4-4z"/><path class="sheet" d="M38 6v12h12"/><text class="sheet-kind" x="31" y="45"></text></svg>';
function sheetNode(kind) {
	const frag = sheetTpl.content.cloneNode(true);
	frag.querySelector(".sheet-kind").textContent = kind;
	return frag;
}

const icon = (path) => `<svg viewBox="0 0 24 24" aria-hidden="true" class="line"><path d="${path}"/></svg>`;
const CLOCK = icon("M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18zm0 4v5l3.5 2");
const PHOTO = icon("M4 5h16v14H4zM4 16l4.5-4.5 3.5 3.5 3-3 5 5M9 9.5a1 1 0 1 0 0-.01");
const TRASH = icon("M4 7h16M9 7V5a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2M6 7l1 13a1.5 1.5 0 0 0 1.5 1.4h7A1.5 1.5 0 0 0 17 20l1-13");

// preview & thumbnail limits
const LOOK_LIMIT = 200e6;
const THUMB_LIMIT = 25e6;
const THUMB_DOWNSCALE_AT = 2e6;
const THUMB_MAX_ENTRIES = 80;
const TEXT_LIMIT = 1e6;
const UPLOAD_LIMIT = 100e6;

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();
const dateFmt = new Intl.DateTimeFormat(undefined, { year: "numeric", month: "short", day: "numeric" });
const dateTimeFmt = new Intl.DateTimeFormat(undefined, { year: "numeric", month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
const nameCollator = new Intl.Collator(undefined, { numeric: true });
const coarsePointer = matchMedia("(pointer: coarse)");
const isMobilePdf = () => coarsePointer.matches || /iPhone|iPad|iPod|Android/i.test(navigator.userAgent);

let bucket;
// active credentials kept in RAM so user can opt into PIN-wrapped persistence
let currentSession = null;
// what lets this session upload / manage files, if a web link brought it (see paste.js)
let uploader = null;
// files sent from here that no version has yet: [{ name, where, size, mtime }]
let pending = [];
// the snapshot on show, by name
let latestName = "";
// last seen 32-byte `omacloud-coordination/changed` marker for lightweight 60s polling
let lastChangedMarker = null;
// decrypted snapshot metadata, cached by snapshot id
let snapshots = new Map();
// lazy-loaded full snapshot list (newest-first) for Versions & Recently Deleted
let fullSnapshots = null;
let deletedCache = null;
// what's still coming of the account's index files (see readIndexes)
let indexes;
// the folders opened so far, from the top: [{ name, tree }]
let trail = [];
// what's open instead of a folder, if anything: "recents", "photos", or "deleted"
let place = null;
let nodes = [];
let shownNodes = [];
let selected = null;
let selectedRow = null;
let multiSelected = new Set();
let selectMode = false;
let searchAll = false;
let lastClickedIndex = -1;
const trees = new Map();
const treeLoads = new Map();
// bounded LRU thumbnail cache: key -> blob URL (oldest evicted & revoked)
const thumbs = new Map();

function thumbGet(key) {
	if (!thumbs.has(key)) return null;
	const url = thumbs.get(key);
	thumbs.delete(key);
	thumbs.set(key, url);
	return url;
}
function thumbSet(key, url) {
	if (thumbs.has(key)) {
		const prev = thumbs.get(key);
		if (prev !== url) URL.revokeObjectURL(prev);
		thumbs.delete(key);
	}
	thumbs.set(key, url);
	while (thumbs.size > THUMB_MAX_ENTRIES) {
		const oldestKey = thumbs.keys().next().value;
		const oldestUrl = thumbs.get(oldestKey);
		thumbs.delete(oldestKey);
		URL.revokeObjectURL(oldestUrl);
	}
}

const kept = (name, fallback) => {
	try {
		return localStorage.getItem(name) || fallback;
	} catch {
		return fallback;
	}
};
const keep = (name, value) => {
	try {
		localStorage.setItem(name, value);
	} catch {}
};
let view = kept("view", "grid");
let sort = kept("sort", "name");
let placeSort = "date";

// What's still coming of the account's index files: a blob's read waits
// on it only until the one that lists it is in.
class Indexes {
	seen = new Set();
	coming = 0;
	failed = null;
	budget = new ByteBudget(MAX_INDEX_TOTAL_BYTES);
	#next = null;
	#wake = null;
	arrived(error) {
		this.coming--;
		if (error) this.failed = error;
		this.#wake?.();
		this.#next = this.#wake = null;
	}
	next() {
		return (this.#next ??= new Promise((wake) => (this.#wake = wake)));
	}
}

async function readIndexes(opened) {
	const these = indexes;
	these.coming++;
	let fresh;
	try {
		[fresh] = await Promise.all([
			bucket.listed("index").then((files) => files.filter((file) => !these.seen.has(file.name))),
			opened,
		]);
	} catch (e) {
		return these.arrived(e);
	}
	fresh.sort((a, b) => ts(b.modified) - ts(a.modified));
	if (fresh.length > 2) fresh.splice(1, 0, fresh.pop());
	for (const { name } of fresh) these.seen.add(name);
	these.coming += fresh.length;
	these.arrived();
	await each(
		fresh,
		async ({ name }) => {
			try {
				let stored = await bucket.read(`index/${name}`, undefined, undefined, {
					maxBytes: MAX_INDEX_BYTES,
					budget: these.budget,
				});
				await reader.addIndex(stored);
				stored = null;
				these.arrived();
			} catch (e) {
				these.seen.delete(name);
				these.arrived(e);
			}
		},
		4,
	);
}

async function locate(id) {
	for (;;) {
		try {
			return await reader.locate(id);
		} catch (e) {
			if (!indexes.coming) throw indexes.failed ?? e;
		}
		await indexes.next();
	}
}

async function readBlob(id, maxBytes) {
	const at = await locate(id);
	const opts = maxBytes !== undefined ? { maxBytes } : undefined;
	return reader.blob(id, await bucket.read(`data/${at.pack.slice(0, 2)}/${at.pack}`, at.offset, at.length, opts));
}

function prepareNode(node) {
	node._lower = node.name.toLowerCase();
	node._ts = ts(node.mtime);
	node._when = node.mtime ? dateFmt.format(new Date(node._ts)) : "";
	if (node.type === "symlink") {
		node._end = "LINK";
		node._kind = "other";
	} else if (node.type !== "dir") {
		const end = ending(node.name);
		node._end = end.slice(0, 4).toUpperCase();
		node._kind = kindOf(node.name).kind;
	}
	return node;
}

async function readTree(id) {
	const cached = trees.get(id);
	if (cached) return cached;
	let loading = treeLoads.get(id);
	if (!loading) {
		loading = readBlob(id, MAX_TREE_BYTES)
			.then((bytes) => {
				const list = JSON.parse(textDecoder.decode(bytes)).nodes.map(prepareNode);
				trees.set(id, list);
				return list;
			})
			.finally(() => treeLoads.delete(id));
		treeLoads.set(id, loading);
	}
	return loading;
}

async function readParts(node, progress) {
	const ids = node.content || [];
	if (!ids.length) return [];
	if (ids.length === 1) {
		const bytes = await readBlob(ids[0]);
		progress?.(1);
		return [bytes];
	}
	const locs = await Promise.all(ids.map(async (id, i) => ({ i, id, ...(await locate(id)) })));
	const runs = coalesceRanges(locs);
	const out = new Array(ids.length);
	let done = 0;
	await each(
		runs,
		async (run) => {
			const packBytes = await bucket.read(`data/${run.pack.slice(0, 2)}/${run.pack}`, run.offset, run.length);
			if (run.items.length === 1) {
				out[run.items[0].i] = await reader.blob(run.items[0].id, packBytes);
			} else {
				const decrypted = await reader.blobs(run.items, packBytes);
				for (let k = 0; k < run.items.length; k++) out[run.items[k].i] = decrypted[k];
			}
			done += run.items.length;
			progress?.(done / ids.length);
		},
		4,
	);
	return out;
}

async function readFileBytes(node, progress) {
	const parts = await readParts(node, progress);
	const total = parts.reduce((sum, p) => sum + p.length, 0);
	const merged = new Uint8Array(total);
	let offset = 0;
	for (const p of parts) (merged.set(p, offset), (offset += p.length));
	return merged;
}

async function readFile(node, progress) {
	return new Blob(await readParts(node, progress), { type: kindOf(node.name).type });
}

async function makeBucket(found) {
	if (found.dropbox) {
		const { Dropbox } = await import("./dropbox.js");
		return new Dropbox(found.dropbox);
	}
	if (found.gdrive) {
		const { Gdrive } = await import("./gdrive.js");
		return new Gdrive(found.gdrive);
	}
	return new Bucket({
		endpoint: found.endpoint,
		bucket: found.bucket,
		root: found.root,
		region: found.region,
		accessKeyId: found.key,
		secretAccessKey: found.secret,
	});
}

async function unlock(found) {
	if (found.master) {
		await reader.load();
		await reader.openKey(found.master);
		return;
	}
	const [, keys] = await Promise.all([reader.load(), bucket.list("keys")]);
	if (!keys.length) {
		const where = found.dropbox ? "this Dropbox" : found.gdrive ? "this Google Drive" : "";
		throw new Error(where ? `There are no Omacloud files in ${where}.` : "There are no Omacloud files here. Check the bucket and its folder.");
	}
	let opened = false;
	for (const key of keys) {
		try {
			await reader.open(found.password, await bucket.read(`keys/${key}`, undefined, undefined, { maxBytes: MAX_KEY_BYTES }));
			opened = true;
			break;
		} catch {}
	}
	if (!opened) throw new Error("The password does not open these files.");
}

// Open Storage at Omacloud directly using the 28-character recovery code.
// Uses existing GET /api/recovery/<root> + GET /api/storage (zero key rotation,
// zero plaintext keys on the server, works on any phone).
export async function openRecoveryCode(code) {
	const status = (words) => ($("signin-status").textContent = words);
	status("Checking recovery code…");
	await reader.load();
	const rootHex = await reader.recoveryRoot(code);
	let recRes;
	try {
		recRes = await fetch(`/api/recovery/${rootHex}`, { cache: "no-store" });
	} catch {
		throw new Error("Could not reach omacloud.computer.");
	}
	if (recRes.status === 404) {
		await cancelBody(recRes);
		throw new Error(
			"No Storage at Omacloud account matches that recovery code. For Google Drive, Dropbox, or your own S3, use Open on a Phone or omacloud web-code.",
		);
	}
	if (!recRes.ok) {
		await cancelBody(recRes);
		throw new Error(`omacloud.computer answered ${recRes.status}.`);
	}
	const { sealed } = await readResponseJson(recRes, { maxBytes: MAX_LINK_BYTES, label: "Recovery record" });
	const planKey = JSON.parse(await reader.recoveryOpen(code, sealed));

	status("Finding your storage…");
	const stRes = await fetch("/api/storage?usage=0", {
		headers: { Authorization: `Bearer ${planKey}` },
		cache: "no-store",
	});
	if (!stRes.ok) {
		await cancelBody(stRes);
		throw new Error(`Could not read storage info (${stRes.status}).`);
	}
	const st = await readResponseJson(stRes, { maxBytes: MAX_LINK_BYTES, label: "Storage record" });
	if (!st.bucket || !st.endpoint) throw new Error("No hosted storage is set up on this account yet.");
	if (!st.record) {
		throw new Error("Your storage key has not synced from your computer yet. Wait a minute or use Open on a Phone.");
	}
	const keyRecord = JSON.parse(st.record);
	const sealedCreds = keyRecord?.keys?.[rootHex];
	if (!sealedCreds) throw new Error("This recovery code cannot open the hosted storage key.");
	const { access_key_id: accessKeyId, secret_access_key: secretAccessKey } = JSON.parse(await reader.recoveryOpen(code, sealedCreds)) ?? {};
	if (!accessKeyId || !secretAccessKey) throw new Error("Hosted storage key record is not an S3 key.");

	status("Opening repository key…");
	const probe = new Bucket({ endpoint: st.endpoint, bucket: st.bucket, root: "", region: "auto", accessKeyId, secretAccessKey });
	const epochFiles = await probe.listRaw("omacloud-coordination/epochs");
	let bestEpoch = null;
	let bestNum = -1;
	for (const f of epochFiles) {
		const m = f.name.match(/^(\d+)\.json$/);
		if (m && Number(m[1]) > bestNum) (bestNum = Number(m[1])), (bestEpoch = f.name);
	}
	if (!bestEpoch) throw new Error("No repository key record found in storage.");
	const epochRec = JSON.parse(
		textDecoder.decode(await probe.readRaw(`omacloud-coordination/epochs/${bestEpoch}`, { maxBytes: MAX_META_BYTES })),
	);
	const sealedEpoch = epochRec?.keys?.[rootHex];
	if (!sealedEpoch) throw new Error("This recovery code cannot open the repository key.");
	const epochSecret = JSON.parse(await reader.recoveryOpen(code, sealedEpoch));
	const repoRoot = epochRec.epoch > 0 ? `omacloud-e${epochRec.epoch}` : "";
	await connectAccount({
		endpoint: st.endpoint,
		bucket: st.bucket,
		root: repoRoot,
		region: "auto",
		key: accessKeyId,
		secret: secretAccessKey,
		master: JSON.stringify(epochSecret.key),
	});
}

function updateSessionButtons() {
	const saved = hasSavedSession();
	$("home-pin").textContent = saved ? "Change PIN" : "Remember with PIN";
	$("remember-pin").textContent = saved ? "PIN saved" : "Remember";
	$("home-signout").hidden = !saved;
	$("sign-out").hidden = !saved;
}

export async function connectAccount(found, upload = null) {
	const status = (words) => ($("signin-status").textContent = words);
	status("Opening…");
	uploader = upload;
	currentSession = { found, upload };
	bucket = await makeBucket(found);
	indexes = new Indexes();
	snapshots = new Map();
	fullSnapshots = null;
	deletedCache = null;
	lastChangedMarker = null;
	const opened = unlock(found);
	readIndexes(opened);
	const [, latest] = await Promise.all([opened.then(() => status("Finding your files…")), newest(opened)]);
	if (!latest) throw new Error(found.master ? "There are no files here. Make a new code on one of your computers." : "No files are synced yet.");
	trail = [{ name: "Files", tree: latest.tree }];
	$("connect").reset();
	$("pasted").value = "";
	status("");
	$("signin").hidden = true;
	updateSessionButtons();
	syncChangedMarker();
	await Promise.all([sidebar(), cssReady]);
	startBackgroundCheck();
	home();
}

function syncChangedMarker() {
	if (typeof bucket?.changedMarker !== "function") return;
	bucket
		.changedMarker()
		.then((m) => {
			if (m !== null) lastChangedMarker = m;
		})
		.catch(() => {});
}

async function newest(opened) {
	const latest = await newestSnapshot(bucket, reader.file, snapshots, opened);
	latestName = latest?.name ?? "";
	return latest;
}

// Lightweight background head-change check while tab is visible: polls the 32-byte
// `omacloud-coordination/changed` marker and only lists `heads/` when it actually moves.
let bgTimer = null;
function startBackgroundCheck() {
	if (bgTimer) clearInterval(bgTimer);
	bgTimer = setInterval(async () => {
		if (document.hidden || !bucket || typeof bucket.latestHeadSnapshot !== "function") return;
		try {
			if (typeof bucket.changedMarker === "function") {
				const marker = await bucket.changedMarker();
				if (marker !== null) {
					if (lastChangedMarker === null) {
						lastChangedMarker = marker;
						return;
					}
					if (marker === lastChangedMarker) return;
					lastChangedMarker = marker;
				}
			}
			const headId = await bucket.latestHeadSnapshot();
			if (headId && headId !== latestName && !$("browser").hidden) {
				const st = $("status");
				if (!st.querySelector(".banner-refresh")) {
					const btn = el("button", { type: "button", className: "banner-refresh", textContent: "Refresh now" });
					btn.addEventListener("click", () => act(manualRefresh));
					st.replaceChildren(document.createTextNode("Newer version available."), btn);
				}
			}
		} catch {}
	}, 60_000);
}

async function refresh() {
	const before = latestName;
	const latest = await newest();
	if (!latest || latest.name === before) return false;
	syncChangedMarker();
	readIndexes();
	everything = undefined;
	fullSnapshots = null;
	deletedCache = null;
	const names = trail.slice(1).map((step) => step.name);
	trail = [{ name: "Files", tree: latest.tree }];
	for (const name of names) {
		const next = (await readTree(trail.at(-1).tree)).find((n) => n.name === name && n.type === "dir");
		if (!next) break;
		trail.push({ name, tree: next.subtree });
	}
	if (pending.length) {
		const have = new Set((await allFiles()).map((file) => `${file.where}/${file.name}`));
		pending = pending.filter((file) => !have.has(`${file.where}/${file.name}`));
	}
	await sidebar();
	if ($("browser").hidden) return true;
	await (place ? openPlace(place) : open());
	return true;
}

async function manualRefresh() {
	say("Checking for updates…");
	const moved = await refresh();
	say(moved ? "Updated to the latest version." : "Up to date.");
}

const folderPath = () =>
	trail
		.slice(1)
		.map((step) => step.name)
		.join("/");

const nodeFullPath = (node) => {
	const dir = node.where !== undefined ? node.where : folderPath();
	return dir ? `${dir}/${node.name}` : node.name;
};

const randomBytes = (n) => crypto.getRandomValues(new Uint8Array(n));
const toHex = (bytes) => [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");

// Notify desktop daemons of new inbox items: rewrite `omacloud-inbox/changed` and
// best-effort bump `omacloud-coordination/changed` so backed-off daemons wake immediately.
async function touchInbox() {
	const markHex = toHex(randomBytes(16));
	const mark = textEncoder.encode(markHex);
	await bucket.put(`${uploader.inbox}/changed`, mark);
	if (typeof bucket.coordPrefix === "function") {
		try {
			await bucket.put(`${bucket.coordPrefix()}/changed`, mark);
			lastChangedMarker = markHex;
		} catch {}
	}
}

async function send(files, where = folderPath()) {
	if (!uploader || !where) throw new Error("Open one of your folders first. Then upload.");
	for (const file of files) {
		if (file.size > UPLOAD_LIMIT) throw new Error(`${file.name} is larger than ${human(UPLOAD_LIMIT)}. A browser cannot upload a file of this size.`);
	}
	let sent = 0;
	try {
		for (const file of files) {
			say(`Uploading ${file.name}…`);
			const content = new Uint8Array(await file.arrayBuffer());
			const sealed = await reader.upload(uploader.seed, uploader.endorsement, `${where}/${file.name}`, file.lastModified, randomBytes(16), content);
			await bucket.put(`${uploader.inbox}/${toHex(randomBytes(12))}`, sealed);
			pending.push(
				prepareNode({
					type: "file",
					name: file.name,
					where,
					size: file.size,
					mtime: new Date(file.lastModified).toISOString(),
					pending: true,
				}),
			);
			sent++;
		}
	} finally {
		if (sent > 0) await touchInbox();
	}
	show();
	say(`Uploaded ${sent} ${sent === 1 ? "file" : "files"}. ${sent === 1 ? "It shows" : "They show"} here after one of your computers receives ${sent === 1 ? "it" : "them"}.`);
	watchForVersion();
}

async function sendAction(op, path, to = "", notify = true) {
	if (!uploader) throw new Error("File edits require opening via Open on a Phone (web link).");
	const sealed = await reader.action(uploader.seed, uploader.endorsement, op, path, to, randomBytes(16));
	await bucket.put(`${uploader.inbox}/${toHex(randomBytes(12))}`, sealed);
	if (notify) {
		await touchInbox();
		watchForVersion();
	}
}

let watching = 0;
function watchForVersion() {
	const mine = ++watching;
	let tries = 0;
	const look = async () => {
		if (mine !== watching || ++tries > 40) return;
		try {
			const moved = await refresh();
			if (moved && !pending.length) return;
		} catch {}
		setTimeout(look, 10_000);
	};
	setTimeout(look, 8_000);
}

function home() {
	$("browser").hidden = true;
	$("home").hidden = false;
}
function leaveHome() {
	$("home").hidden = true;
	$("browser").hidden = false;
}

let everything;
function allFiles() {
	everything ??= filesUnder(trail[0].tree, "", true).catch((e) => {
		everything = undefined;
		throw e;
	});
	return everything;
}
async function filesUnder(tree, where, top = false) {
	const list = await readTree(tree);
	const here = top ? visible(list) : list;
	const files = here.filter((n) => n.type === "file").map((n) => ({ ...n, where }));
	const inside = await each(
		here.filter((n) => n.type === "dir"),
		(n) => filesUnder(n.subtree, where ? `${where}/${n.name}` : n.name),
		4,
	);
	return files.concat(...inside);
}

async function ensureAllSnapshots() {
	fullSnapshots ??= allSnapshots(bucket, reader.file, snapshots).catch((e) => {
		fullSnapshots = null;
		throw e;
	});
	return fullSnapshots;
}

const PLACES = {
	recents: { title: "Recents", empty: "No files yet.", files: async () => placeFiles("recents", await allFiles()) },
	photos: {
		title: "Photos",
		empty: "No pictures in your synced folders.",
		files: async () => placeFiles("photos", await allFiles()),
	},
	deleted: {
		title: "Recently Deleted",
		empty: "No files deleted in the last 30 days.",
		files: async () => {
			if (!deletedCache) {
				const snaps = await ensureAllSnapshots();
				deletedCache = (await recentlyDeleted(snaps, readTree)).map((item) =>
					prepareNode({ ...item, mtime: item.deletedAt, deleted: true }),
				);
			}
			return deletedCache;
		},
	},
};

let navGen = 0;
async function openPlace(name) {
	const mine = ++navGen;
	place = name;
	placeSort = "date";
	searchAll = false;
	$("search-all").setAttribute("aria-pressed", "false");
	say(name === "deleted" ? "Scanning 30-day history…" : "Loading…");
	mark(`place:${name}`);
	$("path").replaceChildren(el("span", { textContent: PLACES[name].title }));
	resetVirtualList();
	$("items").replaceChildren();
	const files = await PLACES[name].files();
	if (navGen !== mine || place !== name) return;
	nodes = files;
	clearSelection();
	$("filter").value = "";
	show();
}

const visible = (list) => list.filter((n) => n.name !== ".omacloud");

async function sidebar() {
	const top = visible(await readTree(trail[0].tree)).filter((n) => n.type === "dir");
	top.sort((a, b) => nameCollator.compare(a.name, b.name));
	const placeBtn = (name, go) => {
		const button = el("button", { type: "button" });
		button.append(folderTpl.content.cloneNode(true), el("span", { textContent: name }));
		button.dataset.name = name;
		button.addEventListener("click", () => act(go));
		return button;
	};
	const special = (name, drawing) => {
		const button = placeBtn(PLACES[name].title, () => openPlace(name));
		button.querySelector("svg").outerHTML = drawing;
		button.dataset.name = `place:${name}`;
		return button;
	};
	$("sidebar").replaceChildren(
		special("recents", CLOCK),
		placeBtn("Browse", () => ((trail = trail.slice(0, 1)), open())),
		special("photos", PHOTO),
		special("deleted", TRASH),
		el("h2", { textContent: "Folders" }),
		...top.map((n) => placeBtn(n.name, () => ((trail = [trail[0], { name: n.name, tree: n.subtree }]), open()))),
	);
}

function mark(name) {
	for (const b of $("sidebar").querySelectorAll("button")) b.setAttribute("aria-current", b.dataset.name === name);
}

async function open() {
	const mine = ++navGen;
	place = null;
	say("Loading…");
	const loaded = visible(await readTree(trail[trail.length - 1].tree));
	if (navGen !== mine) return;
	nodes = loaded;
	clearSelection();
	$("filter").value = "";
	mark(trail.length === 1 ? "Browse" : trail[1].name);
	$("path").replaceChildren(
		...trail.map((step, i) =>
			i === trail.length - 1
				? el("span", { textContent: step.name })
				: el("button", {
						type: "button",
						textContent: step.name,
						onclick: () => ((trail = trail.slice(0, i + 1)), act(open)),
					}),
		),
	);
	show();
}

const sizes = ["bytes", "KB", "MB", "GB", "TB"];
function human(bytes) {
	let i = 0;
	while (bytes >= 1000 && i < sizes.length - 1) (bytes /= 1000), i++;
	return `${i ? bytes.toFixed(1) : bytes} ${sizes[i]}`;
}
const when = (node) => node._when ?? (node.mtime ? dateFmt.format(new Date(node.mtime)) : "");

const orders = {
	name: (a, b) => nameCollator.compare(a.name, b.name),
	date: (a, b) => (b._ts ?? ts(b.mtime)) - (a._ts ?? ts(a.mtime)),
	size: (a, b) => (b.size || 0) - (a.size || 0),
};

// Client-side thumbnail downscale for large images (>2 MB) so RAM stays tiny.
async function makeThumbUrl(node) {
	const blob = await readFile(node);
	if ((node.size || 0) > THUMB_DOWNSCALE_AT && typeof createImageBitmap === "function" && kindOf(node.name).type !== "image/svg+xml") {
		try {
			const bmp = await createImageBitmap(blob);
			const maxDim = 360;
			const scale = Math.min(1, maxDim / Math.max(bmp.width, bmp.height));
			const w = Math.max(1, Math.round(bmp.width * scale));
			const h = Math.max(1, Math.round(bmp.height * scale));
			const canvas = document.createElement("canvas");
			canvas.width = w;
			canvas.height = h;
			canvas.getContext("2d").drawImage(bmp, 0, 0, w, h);
			bmp.close();
			const small = await new Promise((resolve) => canvas.toBlob(resolve, "image/jpeg", 0.8));
			if (small) return URL.createObjectURL(small);
		} catch {}
	}
	return URL.createObjectURL(blob);
}

const waiting = [];
let waitingHead = 0;
let drawing = 0;
async function drawNext() {
	while (drawing < 3 && waitingHead < waiting.length) {
		const { node, art } = waiting[waitingHead++];
		if (waitingHead === waiting.length) (waiting.length = 0), (waitingHead = 0);
		if (!art.isConnected) continue;
		drawing++;
		try {
			const key = node.content.join();
			let url = thumbGet(key);
			if (!url) {
				url = await makeThumbUrl(node);
				thumbSet(key, url);
			}
			if (art.isConnected) art.replaceChildren(el("img", { src: url, alt: "", loading: "lazy", decoding: "async" }));
		} catch {}
		drawing--;
	}
}
const seen = new IntersectionObserver(
	(entries) => {
		for (const entry of entries) {
			if (!entry.isIntersecting) continue;
			seen.unobserve(entry.target);
			waiting.push({ node: entry.target.node, art: entry.target });
			drawNext();
		}
	},
	{ root: $("items"), rootMargin: "200px" },
);

function clearSelection() {
	selected = null;
	selectedRow = null;
	multiSelected.clear();
	lastClickedIndex = -1;
	updateToolbarSelection();
}

function selectedFiles() {
	if (multiSelected.size > 0) return [...multiSelected].filter((n) => n.type === "file" && !n.pending);
	return selected && selected.type === "file" && !selected.pending ? [selected] : [];
}

function updateToolbarSelection() {
	const files = selectedFiles();
	const dl = $("download");
	dl.disabled = files.length === 0;
	dl.textContent = files.length > 1 ? `Download ZIP (${files.length})` : "Download";
	const inFolder = !place && trail.length > 1;
	const canMutate = Boolean(uploader && inFolder && !searchAll);
	$("mkdir").hidden = !canMutate;
	$("rename").hidden = !canMutate;
	$("delete-item").hidden = !canMutate;
	const singleMutable = canMutate && selected && !selected.pending && multiSelected.size <= 1;
	$("rename").disabled = !singleMutable;
	$("delete-item").disabled = !canMutate || (multiSelected.size === 0 && (!selected || selected.pending));
	const inDeleted = place === "deleted";
	$("put-back").hidden = !inDeleted;
	$("put-back").disabled = !inDeleted || files.length === 0;
}

let searchGen = 0;
let virtualMode = "grid";
let showFromContext = false;
let lastWindow = null;
let renderRaf = 0;
const renderedRows = new Map();
const measuredHeights = { grid: 0, list: 0 };
const topSpacerEl = el("div", { className: "v-spacer" });
topSpacerEl.setAttribute("aria-hidden", "true");
const bottomSpacerEl = el("div", { className: "v-spacer" });
bottomSpacerEl.setAttribute("aria-hidden", "true");

function resetVirtualList() {
	for (const row of renderedRows.values()) {
		const art = row.firstElementChild;
		if (art?.node) seen.unobserve(art);
	}
	renderedRows.clear();
	lastWindow = null;
	waiting.length = 0;
	waitingHead = 0;
	seen.disconnect();
	selectedRow = null;
}

function buildItemRow(node, index) {
	const art = el("div", { className: "art" });
	const folder = node.type === "dir";
	if (folder) art.append(folderTpl.content.cloneNode(true));
	else art.append(sheetNode(node._end ?? ending(node.name).slice(0, 4).toUpperCase()));
	if (!folder && node.type !== "symlink" && (node._kind ?? kindOf(node.name).kind) === "image" && (node.size || 0) <= THUMB_LIMIT && node.content?.length) {
		const key = node.content.join();
		const cachedUrl = thumbGet(key);
		if (cachedUrl) {
			art.replaceChildren(el("img", { src: cachedUrl, alt: "", loading: "lazy", decoding: "async" }));
		} else {
			art.node = node;
			seen.observe(art);
		}
	}
	const detail = folder
		? ""
		: node.type === "symlink"
			? `→ ${node.linktarget || ""}`
			: node.pending
				? "Waiting for a computer"
				: human(node.size || 0);
	const from = showFromContext ? node.where || "Files" : "";
	const row = el(
		"div",
		{ className: "item", role: "option" },
		art,
		el("div", { className: "name", textContent: node.name, title: from ? `${from}/${node.name}` : node.name }),
	);
	const date = when(node);
	if (virtualMode === "list") {
		row.append(el("div", { className: "detail when", textContent: date }));
		row.append(el("div", { className: "detail", textContent: from || detail, title: from || detail }));
	} else {
		row.append(el("div", { className: "detail", textContent: from || detail || date }));
	}
	const isSelected = multiSelected.has(node) || node === selected;
	row.setAttribute("aria-selected", isSelected);
	if (node === selected) selectedRow = row;
	if (node.pending) row.classList.add("pending");
	else row.dataset.index = String(index);
	return row;
}

function currentLayout(items) {
	const rootFontPx = parseFloat(getComputedStyle(document.documentElement).fontSize) || 16;
	const measuredRowHeight = virtualMode === "photos" ? 0 : measuredHeights[virtualMode] || 0;
	return gridLayout({
		containerWidth: items.clientWidth || window.innerWidth,
		mode: virtualMode,
		rootFontPx,
		measuredRowHeight,
	});
}

function renderVirtualWindow(force = false) {
	const items = $("items");
	if (!shownNodes.length) return;
	const layout = currentLayout(items);
	const win = virtualWindow({
		total: shownNodes.length,
		scrollTop: items.scrollTop,
		viewportHeight: items.clientHeight || window.innerHeight,
		cols: layout.cols,
		rowHeight: layout.rowHeight,
		gap: layout.gap,
		padTop: layout.padTop,
	});
	if (
		!force &&
		lastWindow &&
		lastWindow.startIndex === win.startIndex &&
		lastWindow.endIndex === win.endIndex &&
		lastWindow.topSpacer === win.topSpacer &&
		lastWindow.bottomSpacer === win.bottomSpacer
	) {
		return;
	}
	lastWindow = win;
	for (const [idx, row] of renderedRows) {
		if (idx < win.startIndex || idx >= win.endIndex) {
			const art = row.firstElementChild;
			if (art?.node) seen.unobserve(art);
			renderedRows.delete(idx);
		}
	}
	const children = [];
	if (win.topSpacer > 0) {
		topSpacerEl.style.height = `${win.topSpacer}px`;
		children.push(topSpacerEl);
	}
	selectedRow = null;
	for (let i = win.startIndex; i < win.endIndex; i++) {
		const node = shownNodes[i];
		let row = renderedRows.get(i);
		if (!row) {
			row = buildItemRow(node, i);
			renderedRows.set(i, row);
		} else {
			const isSelected = multiSelected.has(node) || node === selected;
			row.setAttribute("aria-selected", isSelected);
			if (node === selected) selectedRow = row;
		}
		children.push(row);
	}
	if (win.bottomSpacer > 0) {
		bottomSpacerEl.style.height = `${win.bottomSpacer}px`;
		children.push(bottomSpacerEl);
	}
	items.replaceChildren(...children);
	if (virtualMode !== "photos" && !measuredHeights[virtualMode]) {
		const sample = renderedRows.get(win.startIndex);
		const h = sample?.getBoundingClientRect().height || 0;
		if (h > 20) measuredHeights[virtualMode] = h;
	}
}

function scheduleVirtualRender() {
	if (renderRaf || !shownNodes.length) return;
	renderRaf = requestAnimationFrame(() => {
		renderRaf = 0;
		renderVirtualWindow(false);
	});
}

function ensureIndexMounted(index) {
	const items = $("items");
	const layout = currentLayout(items);
	const nextTop = scrollTopForIndex({
		index,
		cols: layout.cols,
		rowHeight: layout.rowHeight,
		gap: layout.gap,
		padTop: layout.padTop,
		scrollTop: items.scrollTop,
		viewportHeight: items.clientHeight || window.innerHeight,
	});
	if (nextTop !== items.scrollTop) items.scrollTop = nextTop;
	renderVirtualWindow(true);
	return renderedRows.get(index) || items.querySelector(`[data-index="${index}"]`);
}

$("items").addEventListener("scroll", scheduleVirtualRender, { passive: true });
if (typeof ResizeObserver === "function") {
	new ResizeObserver(() => {
		measuredHeights.grid = 0;
		measuredHeights.list = 0;
		scheduleVirtualRender();
	}).observe($("items"));
}

async function show() {
	const find = $("filter").value.trim().toLowerCase();
	const globalSearch = searchAll && Boolean(find) && !place;
	let sourceNodes = nodes;
	if (globalSearch) {
		const mine = ++searchGen;
		say("Searching all folders…");
		const all = await allFiles();
		if (mine !== searchGen) return;
		sourceNodes = all;
	}
	const sent = place || globalSearch ? [] : pending.filter((file) => file.where === folderPath() && !nodes.some((n) => n.name === file.name));
	const shown = [...sourceNodes, ...sent].filter(
		(n) => !find || (n._lower ?? n.name.toLowerCase()).includes(find) || (n.where && n.where.toLowerCase().includes(find)),
	);
	$("upload").hidden = !uploader || !!place || trail.length < 2;
	$("search-all").hidden = !!place;
	if (place || globalSearch) shown.sort(orders[placeSort]);
	else shown.sort((a, b) => (b.type === "dir") - (a.type === "dir") || orders[sort](a, b));
	shownNodes = shown;
	showFromContext = Boolean(place || globalSearch);
	resetVirtualList();

	const items = $("items");
	const photos = place === "photos";
	virtualMode = photos ? "photos" : view;
	items.className = photos ? "grid photos" : view;
	items.scrollTop = 0;
	const toggle = $("as-grid").parentElement;
	if (toggle) toggle.hidden = photos;
	$("download").hidden = photos && !selectMode;
	$("as-grid").setAttribute("aria-pressed", view === "grid");
	$("as-list").setAttribute("aria-pressed", view === "list");
	$("sort").value = place || globalSearch ? placeSort : sort;
	if (!shown.length) {
		const nothing = place ? PLACES[place].empty : "This folder is empty.";
		items.replaceChildren(el("p", { className: "empty", textContent: find ? "No item has that name." : nothing }));
	} else {
		renderVirtualWindow(true);
	}
	updateToolbarSelection();
	say(`${shown.length} ${shown.length === 1 ? "item" : "items"}`);
}

function syncSelectionDom() {
	for (const row of $("items").querySelectorAll(".item[data-index]")) {
		const node = shownNodes[Number(row.dataset.index)];
		row.setAttribute("aria-selected", multiSelected.has(node) || node === selected);
	}
	updateToolbarSelection();
}

function choose(node, row, index, event = null) {
	const isMulti = selectMode || event?.ctrlKey || event?.metaKey;
	if (event?.shiftKey && lastClickedIndex >= 0 && index >= 0) {
		const [lo, hi] = [Math.min(lastClickedIndex, index), Math.max(lastClickedIndex, index)];
		for (let i = lo; i <= hi; i++) if (shownNodes[i] && !shownNodes[i].pending) multiSelected.add(shownNodes[i]);
		selected = node;
		selectedRow = row;
		syncSelectionDom();
		return;
	}
	if (isMulti) {
		if (multiSelected.size === 0 && selected && selected !== node) multiSelected.add(selected);
		if (multiSelected.has(node)) multiSelected.delete(node);
		else multiSelected.add(node);
		selected = multiSelected.has(node) ? node : [...multiSelected].at(-1) ?? null;
		selectedRow = row;
		lastClickedIndex = index;
		syncSelectionDom();
		return;
	}
	multiSelected.clear();
	selected = node;
	selectedRow = row;
	lastClickedIndex = index;
	syncSelectionDom();
}

async function activate(node) {
	if (node.type === "dir") {
		trail.push({ name: node.name, tree: node.subtree });
		return open();
	}
	if (node.type === "symlink") {
		say(`Symlink → ${node.linktarget || "(unknown target)"}`);
		return;
	}
	if (node.type === "file") return look(node);
}

function save(blob, name) {
	const link = el("a", { href: URL.createObjectURL(blob), download: name });
	link.click();
	setTimeout(() => URL.revokeObjectURL(link.href), 60_000);
}

async function download(node) {
	const blob = await readFile(node, (done) => say(`Downloading ${node.name} (${Math.round(done * 100)}%)…`));
	save(blob, node.name);
	say(`Downloaded ${node.name}.`);
}

async function downloadSelected() {
	const files = selectedFiles();
	if (!files.length) return;
	if (files.length === 1) return download(files[0]);
	const entries = [];
	for (let i = 0; i < files.length; i++) {
		const file = files[i];
		say(`Preparing ZIP (${i + 1} / ${files.length}): ${file.name}…`);
		const bytes = await readFileBytes(file);
		entries.push({ name: file.name, bytes, mtime: file._ts || Date.now() });
	}
	const zipBytes = buildZip(entries);
	save(new Blob([zipBytes], { type: "application/zip" }), "omacloud-files.zip");
	say(`Downloaded ${files.length} files as omacloud-files.zip.`);
}

async function putBackDeleted() {
	const files = selectedFiles();
	if (!files.length) return;
	if (!uploader) {
		// Read-only session: download the deleted file directly so the user still recovers it!
		return downloadSelected();
	}
	let count = 0;
	try {
		for (const node of files) {
			const target = node.path || nodeFullPath(node);
			say(`Restoring ${node.name}…`);
			const content = await readFileBytes(node);
			const sealed = await reader.upload(uploader.seed, uploader.endorsement, target, node._ts || Date.now(), randomBytes(16), content);
			await bucket.put(`${uploader.inbox}/${toHex(randomBytes(12))}`, sealed);
			count++;
		}
	} finally {
		if (count > 0) await touchInbox();
	}
	watchForVersion();
	say(`Sent ${count} deleted ${count === 1 ? "file" : "files"} back to your computer to restore.`);
}

// Reusable clean modal dialog for New Folder / Rename / Delete confirmation.
let actionHandler = null;
function openActionModal({ title, body = "", label = "", value = "", submitLabel, onSubmit }) {
	$("action-title").textContent = title;
	$("action-body").textContent = body;
	$("action-body").hidden = !body;
	$("action-field").hidden = !label;
	$("action-label").textContent = label;
	$("action-input").value = value;
	$("action-input").required = Boolean(label);
	$("action-error").textContent = "";
	$("action-submit").textContent = submitLabel;
	actionHandler = onSubmit;
	$("action-dialog").showModal();
	if (label) ($("action-input").focus(), $("action-input").select());
}
$("action-cancel").addEventListener("click", () => $("action-dialog").close());
$("action-form").addEventListener("submit", async (e) => {
	e.preventDefault();
	if (!actionHandler) return;
	const val = $("action-input").value.trim();
	try {
		await actionHandler(val);
		$("action-dialog").close();
	} catch (err) {
		$("action-error").textContent = err.message;
	}
});

// Quick Look viewer with swipe navigation, pinch/double-tap zoom, and mobile-safe PDF fallback.
let looking = null;
let imgScale = 1;
let imgTx = 0;
let imgTy = 0;
function applyZoom(img) {
	img.style.transform = imgScale === 1 ? "" : `translate(${imgTx}px, ${imgTy}px) scale(${imgScale})`;
}
function attachImageGestures(img) {
	imgScale = 1;
	imgTx = 0;
	imgTy = 0;
	let lastTap = 0;
	let pinchStartDist = 0;
	let pinchStartScale = 1;
	img.addEventListener("touchend", (e) => {
		if (e.touches.length === 0 && e.changedTouches.length === 1) {
			const now = Date.now();
			if (now - lastTap < 300) {
				imgScale = imgScale > 1 ? 1 : 2.2;
				imgTx = 0;
				imgTy = 0;
				applyZoom(img);
			}
			lastTap = now;
		}
	});
	img.addEventListener(
		"touchstart",
		(e) => {
			if (e.touches.length === 2) {
				pinchStartDist = Math.hypot(
					e.touches[0].clientX - e.touches[1].clientX,
					e.touches[0].clientY - e.touches[1].clientY,
				);
				pinchStartScale = imgScale;
			}
		},
		{ passive: true },
	);
	img.addEventListener(
		"touchmove",
		(e) => {
			if (e.touches.length === 2 && pinchStartDist > 0) {
				e.preventDefault();
				const dist = Math.hypot(
					e.touches[0].clientX - e.touches[1].clientX,
					e.touches[0].clientY - e.touches[1].clientY,
				);
				imgScale = Math.max(1, Math.min(4, pinchStartScale * (dist / pinchStartDist)));
				if (imgScale === 1) (imgTx = 0), (imgTy = 0);
				applyZoom(img);
			}
		},
		{ passive: false },
	);
}

function lookable(node) {
	const files = shownNodes.filter((n) => n.type === "file" && !n.pending);
	return { files, at: files.indexOf(node) };
}
function step(by) {
	if (!looking) return;
	const { files, at } = lookable(looking.node);
	const next = at < 0 ? null : files[at + by];
	if (!next) return;
	const idx = shownNodes.indexOf(next);
	const row = idx >= 0 ? ensureIndexMounted(idx) : null;
	if (row) choose(next, row, idx);
	act(() => look(next));
}

async function openVersions(node) {
	const path = node.path || nodeFullPath(node);
	const segments = path.split("/").filter(Boolean);
	$("versions-title").textContent = `Versions of ${node.name}`;
	$("versions-status").textContent = "Loading version history…";
	$("versions-list").replaceChildren();
	$("versions-dialog").showModal();
	try {
		const snaps = await ensureAllSnapshots();
		const list = await fileVersions(snaps, readTree, segments);
		if (!list.length) {
			$("versions-status").textContent = "No saved versions found for this file.";
			return;
		}
		$("versions-status").textContent = `${list.length} ${list.length === 1 ? "saved version" : "saved versions"}`;
		$("versions-list").replaceChildren(
			...list.map((v, idx) => {
				const btn = el("button", { type: "button", textContent: "Download" });
				btn.addEventListener("click", () =>
					act(async () => {
						btn.textContent = "Downloading…";
						btn.disabled = true;
						try {
							const blob = await readFile(v.node);
							save(blob, idx === 0 ? node.name : `${node.name.replace(/(\.[^.]+)?$/, `.v${list.length - idx}$1`)}`);
						} finally {
							btn.textContent = "Download";
							btn.disabled = false;
						}
					}),
				);
				return el(
					"div",
					{ className: "version-row" },
					el(
						"div",
						{ className: "version-meta" },
						el("strong", { textContent: v.time ? dateTimeFmt.format(new Date(ts(v.time))) : `Version ${list.length - idx}` }),
						el("span", { textContent: `${v.hostname || "computer"} · ${human(v.size)}` }),
					),
					btn,
				);
			}),
		);
	} catch (e) {
		$("versions-status").textContent = e.message;
	}
}

async function look(node) {
	const { kind } = kindOf(node.name);
	const body = $("look-body");
	const none = (words) => {
		const art = el("div", { className: "art" });
		art.append(sheetNode(node._end ?? ending(node.name).slice(0, 4).toUpperCase()));
		body.replaceChildren(el("div", { className: "none" }, art, el("p", { textContent: words })));
	};
	if (looking?.url) URL.revokeObjectURL(looking.url);
	looking = { node, url: null };
	const mine = looking;
	$("look-name").textContent = node.name;
	$("look-versions").hidden = Boolean(node.deleted);
	const { files, at } = lookable(node);
	$("look-count").textContent = files.length > 1 && at >= 0 ? `${at + 1} / ${files.length}` : "";
	$("look-prev").hidden = $("look-next").hidden = files.length < 2 || at < 0;
	$("look-prev").disabled = at <= 0;
	$("look-next").disabled = at >= files.length - 1;
	none(`${human(node.size || 0)} · ${when(node)}`);
	if (!$("look").open) $("look").showModal();
	if ((node.size || 0) > LOOK_LIMIT) {
		return none(`Too large to preview in browser (${human(node.size || 0)}) — use Download.`);
	}
	if (kind === "text" && (node.size || 0) > TEXT_LIMIT) {
		return none(`Text file is ${human(node.size || 0)} — use Download to open locally.`);
	}
	if (kind === "other") return;

	none("Loading…");
	const blob = await readFile(node, (pct) => {
		if (looking === mine && (node.size || 0) > 4e6) none(`Loading (${Math.round(pct * 100)}%)…`);
	});
	if (looking !== mine) return;
	if (kind === "text") {
		const text = await blob.text();
		if (looking !== mine) return;
		return body.replaceChildren(el("pre", { textContent: text }));
	}
	mine.url = URL.createObjectURL(blob);
	if (kind === "pdf" && isMobilePdf()) {
		const openBtn = el("button", { type: "button", className: "primary", textContent: "Open PDF" });
		openBtn.addEventListener("click", () => window.open(mine.url, "_blank", "noopener"));
		const dlBtn = el("button", { type: "button", textContent: "Download PDF" });
		dlBtn.addEventListener("click", () => save(blob, node.name));
		return body.replaceChildren(
			el(
				"div",
				{ className: "pdf-card" },
				el("strong", { textContent: node.name }),
				el("p", { className: "note", textContent: `${human(node.size || 0)} · PDF document` }),
				el("div", { className: "pdf-actions" }, openBtn, dlBtn),
			),
		);
	}
	const shows = {
		image: () => {
			const img = el("img", { src: mine.url, alt: node.name });
			attachImageGestures(img);
			return img;
		},
		video: () => el("video", { src: mine.url, controls: true, autoplay: true, playsInline: true }),
		audio: () => el("audio", { src: mine.url, controls: true, autoplay: true }),
		pdf: () => el("iframe", { src: mine.url, title: node.name }),
	};
	body.replaceChildren(shows[kind]());
}

// Horizontal swipe left/right in Quick Look (when not zoomed in).
let swipeX = 0;
let swipeY = 0;
$("look-body").addEventListener(
	"touchstart",
	(e) => {
		if (e.touches.length === 1 && imgScale === 1) {
			swipeX = e.touches[0].clientX;
			swipeY = e.touches[0].clientY;
		} else {
			swipeX = 0;
		}
	},
	{ passive: true },
);
$("look-body").addEventListener(
	"touchend",
	(e) => {
		if (!swipeX || imgScale > 1 || e.changedTouches.length !== 1) return;
		const dx = e.changedTouches[0].clientX - swipeX;
		const dy = e.changedTouches[0].clientY - swipeY;
		swipeX = 0;
		if (Math.abs(dx) > 60 && Math.abs(dx) > Math.abs(dy) * 1.5) step(dx < 0 ? 1 : -1);
	},
	{ passive: true },
);

async function act(work) {
	try {
		await work();
	} catch (e) {
		(!$("home").hidden ? $("home-status") : $("browser").hidden ? $("signin-status") : $("status")).textContent = e.message;
	}
}

export async function follow({ seed, address }) {
	const status = (words) => ($("signin-status").textContent = words);
	const again = "Make a new link on your computer. Use Open on a Phone in Omacloud, or run omacloud web-link.";
	status("Opening your link…");
	let response;
	try {
		[, response] = await Promise.all([reader.load(), fetch(address, { cache: "no-store" })]);
	} catch {
		throw new Error("The bucket did not answer. Make sure that its CORS rule lets this site read it.");
	}
	if (!response.ok) {
		await cancelBody(response);
		throw new Error(`This link expired or was closed. ${again}`);
	}
	let found;
	try {
		const sealed = await readResponseBytes(response, { maxBytes: MAX_LINK_BYTES, label: "Web link" });
		found = account(await reader.unseal(seed, sealed));
	} catch {}
	if (!found) throw new Error(`This link is damaged. ${again}`);
	await connectAccount(found, found.upload);
}

// Item clicks: supports single click/select, Ctrl/Cmd/Shift multi-select, mobile select mode, and gallery open.
const itemOf = (event) => {
	const row = event.target.closest(".item[data-index]");
	if (!row) return null;
	const index = Number(row.dataset.index);
	return { row, index, node: shownNodes[index] };
};
$("items").addEventListener("click", (event) => {
	const hit = itemOf(event);
	if (!hit?.node) return;
	if (selectMode || event.ctrlKey || event.metaKey || event.shiftKey) {
		choose(hit.node, hit.row, hit.index, event);
		return;
	}
	const opens = coarsePointer.matches || place === "photos" || hit.node === selected;
	choose(hit.node, hit.row, hit.index);
	if (opens) act(() => activate(hit.node));
});

$("upload").addEventListener("click", () => $("files").click());
$("files").addEventListener("change", (event) => {
	const files = [...event.target.files];
	event.target.value = "";
	if (files.length) act(() => send(files));
});
const canDrop = () => uploader && !place && trail.length > 1;
$("items").addEventListener("dragover", (event) => {
	if (!canDrop()) return;
	event.preventDefault();
	$("items").classList.add("dropping");
});
$("items").addEventListener("dragleave", () => $("items").classList.remove("dropping"));
$("items").addEventListener("drop", (event) => {
	$("items").classList.remove("dropping");
	if (!canDrop()) return;
	event.preventDefault();
	const files = [...event.dataTransfer.files];
	if (files.length) act(() => send(files));
});

$("refresh").addEventListener("click", () => act(manualRefresh));
$("search-all").addEventListener("click", () => {
	searchAll = !searchAll;
	$("search-all").setAttribute("aria-pressed", String(searchAll));
	show();
});
$("select-mode").addEventListener("click", () => {
	selectMode = !selectMode;
	$("select-mode").setAttribute("aria-pressed", String(selectMode));
	if (!selectMode) clearSelection();
	else show();
});

$("mkdir").addEventListener("click", () => {
	const dir = folderPath();
	if (!dir) return;
	openActionModal({
		title: "New folder",
		label: "Folder name",
		submitLabel: "Create",
		onSubmit: async (name) => {
			if (!name || name.includes("/") || name.startsWith(".")) throw new Error("Choose a plain folder name.");
			await sendAction("mkdir", `${dir}/${name}`);
			pending.push(prepareNode({ type: "dir", name, where: dir, pending: true }));
			show();
			say(`Creating folder "${name}" on your computer…`);
		},
	});
});

$("rename").addEventListener("click", () => {
	if (!selected || selected.pending) return;
	const target = selected;
	const dir = folderPath();
	openActionModal({
		title: `Rename ${target.name}`,
		label: "New name",
		value: target.name,
		submitLabel: "Rename",
		onSubmit: async (nextName) => {
			if (!nextName || nextName.includes("/") || nextName.startsWith(".")) throw new Error("Choose a plain file or folder name.");
			if (nextName === target.name) return;
			await sendAction("rename", `${dir}/${target.name}`, `${dir}/${nextName}`);
			say(`Renaming "${target.name}" to "${nextName}" on your computer…`);
		},
	});
});

$("delete-item").addEventListener("click", () => {
	const targets = multiSelected.size > 0 ? [...multiSelected].filter((n) => !n.pending) : selected && !selected.pending ? [selected] : [];
	if (!targets.length) return;
	const dir = folderPath();
	openActionModal({
		title: targets.length === 1 ? `Delete ${targets[0].name}?` : `Delete ${targets.length} items?`,
		body: "Your computer removes them on its next sync. You can recover deleted files for 30 days from Recently Deleted.",
		submitLabel: "Delete",
		onSubmit: async () => {
			let queued = 0;
			try {
				for (const item of targets) {
					await sendAction("delete", `${dir}/${item.name}`, "", false);
					queued++;
				}
			} finally {
				if (queued > 0) {
					await touchInbox();
					watchForVersion();
				}
			}
			clearSelection();
			say(`Scheduled deletion of ${targets.length} ${targets.length === 1 ? "item" : "items"} on your computer…`);
		},
	});
});

$("put-back").addEventListener("click", () => act(putBackDeleted));

// PIN persistence modal
const openPinModal = () => {
	$("pin-form").reset();
	$("pin-error").textContent = "";
	$("pin-dialog").showModal();
	$("pin-first").focus();
};
$("home-pin").addEventListener("click", openPinModal);
$("remember-pin").addEventListener("click", openPinModal);
$("pin-cancel").addEventListener("click", () => $("pin-dialog").close());
$("pin-form").addEventListener("submit", async (e) => {
	e.preventDefault();
	const a = $("pin-first").value;
	const b = $("pin-second").value;
	if (a.length < 4) return ($("pin-error").textContent = "PIN must be at least 4 characters.");
	if (a !== b) return ($("pin-error").textContent = "PINs do not match.");
	if (!currentSession) return;
	try {
		$("pin-error").textContent = "Encrypting…";
		await saveSessionWithPin(a, currentSession.found, currentSession.upload);
		$("pin-form").reset();
		$("pin-dialog").close();
		updateSessionButtons();
		const msg = "Session encrypted with your PIN. Next time you return, unlock with your PIN.";
		if (!$("home").hidden) $("home-status").textContent = msg;
		else say(msg);
	} catch (err) {
		$("pin-error").textContent = err.message;
	}
});

// Lock keeps PIN-wrapped session in storage (only clears RAM); Sign Out wipes storage too.
const doLock = () => location.reload();
const doSignOut = () => (clearSavedSession(), location.reload());
$("lock").addEventListener("click", doLock);
$("home-lock").addEventListener("click", doLock);
$("sign-out").addEventListener("click", doSignOut);
$("home-signout").addEventListener("click", doSignOut);

$("home-files").addEventListener("click", () => (leaveHome(), act(() => ((trail = trail.slice(0, 1)), open()))));
$("home-photos").addEventListener("click", () => (leaveHome(), act(() => openPlace("photos"))));
$("home-recents").addEventListener("click", () => (leaveHome(), act(() => openPlace("recents"))));
$("home-deleted").addEventListener("click", () => (leaveHome(), act(() => openPlace("deleted"))));
$("go-home").addEventListener("click", home);

$("look").addEventListener("close", () => {
	if (looking?.url) URL.revokeObjectURL(looking.url);
	looking = null;
	$("look-body").replaceChildren();
});
$("look-close").addEventListener("click", () => $("look").close());
$("look-prev").addEventListener("click", () => step(-1));
$("look-next").addEventListener("click", () => step(1));
$("look-versions").addEventListener("click", () => looking && act(() => openVersions(looking.node)));
$("versions-close").addEventListener("click", () => $("versions-dialog").close());
$("look").addEventListener("keydown", (event) => {
	if (event.target.closest("video, audio") || event.altKey || event.ctrlKey || event.metaKey) return;
	if (event.key === "ArrowLeft") step(-1);
	if (event.key === "ArrowRight") step(1);
});
$("look-body").addEventListener("click", (event) => event.target === event.currentTarget && $("look").close());
$("look-download").addEventListener("click", () => looking && act(() => download(looking.node)));

$("filter").addEventListener("input", () => act(show));
$("sort").addEventListener("change", (event) => {
	if (place || searchAll) placeSort = event.target.value;
	else (sort = event.target.value), keep("sort", sort);
	show();
});
$("as-grid").addEventListener("click", () => ((view = "grid"), keep("view", view), show()));
$("as-list").addEventListener("click", () => ((view = "list"), keep("view", view), show()));
$("download").addEventListener("click", () => act(downloadSelected));
$("items").addEventListener("keydown", (event) => {
	if (event.key === "Enter" && selected) act(() => activate(selected));
	if (event.key === "Backspace" && trail.length > 1) (trail.pop(), act(open));
});
document.addEventListener("keydown", (event) => {
	if ($("browser").hidden || $("look").open || event.altKey || event.ctrlKey || event.metaKey) return;
	if (event.key === "/" && !event.target.closest("input, textarea, select")) {
		event.preventDefault();
		$("filter").focus();
	} else if (event.key === "Escape" && event.target === $("filter")) {
		if ($("filter").value) ($("filter").value = "", show());
		$("filter").blur();
	}
});
