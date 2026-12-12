// Omacloud in a browser: lightweight sign-in entry. The file browser,
// storage clients, and WebAssembly reader load only when opening an account.

import { linked, pasted } from "./paste.js";
import { prefetch } from "./wasm.js";

const $ = (id) => document.getElementById(id);
const status = (words) => ($("signin-status").textContent = words);

// the file browser, and the WebAssembly it decrypts with, side by side
let browserMod;
const loadBrowser = () => {
	prefetch();
	return (browserMod ??= import("./browser.js").catch((e) => {
		browserMod = undefined;
		throw e;
	}));
};

async function run(work) {
	try {
		await work();
	} catch (e) {
		status(e.message);
		$("connect").scrollIntoView({ behavior: "smooth", block: "center" });
	}
}

const fill = (form, found) => {
	for (const [name, value] of Object.entries(found)) if (form.elements[name]) form.elements[name].value = value || "";
};

$("pasted").addEventListener("input", (event) => {
	const text = event.target.value.trim();
	const found = pasted(text);
	const form = $("connect");
	if (!found) {
		status(text ? "This is not a web code. Paste all the text that omacloud web-code prints, or enter the values by hand." : "");
		return;
	}
	fill(form, found);
	loadBrowser();
	// a Dropbox or a Google Drive has nothing more to enter: open it
	if (found.dropbox || found.gdrive) {
		return found.master || found.password
			? run(async () => (await loadBrowser()).connectAccount(found))
			: status(`Found your ${found.dropbox ? "Dropbox" : "Google Drive"}, but the password is missing. Paste the full code.`);
	}
	const missing = !found.key || !found.secret || !(found.master || found.password);
	status(
		missing
			? `Found ${found.bucket}, but its key or the password is missing. Paste the full code.`
			: `Found ${found.bucket} at ${new URL(found.endpoint).host}. Press Open.`,
	);
});

// a field left empty while they're folded away: show them
$("connect").addEventListener("invalid", () => ($("byhand").open = true), true);
$("connect").addEventListener("submit", (event) => {
	event.preventDefault();
	const code = pasted($("pasted").value.trim());
	// by hand, every field is needed; a code may hold what no field does (the
	// repository's key, a Dropbox)
	if (!code && !event.target.reportValidity()) return;
	// the fields, typed or filled from a paste, over what a paste said that
	// no field holds (a Dropbox)
	const typed = [...new FormData(event.target)]
		.map(([name, value]) => [name, name === "password" ? value : value.trim()])
		.filter(([, value]) => value);
	const found = { ...code, ...Object.fromEntries(typed) };
	run(async () => (await loadBrowser()).connectAccount(found));
});

// Warm the browser module on first sign-in interaction so a click is instant.
const warm = () => void loadBrowser();
$("connect").addEventListener("pointerdown", warm, { once: true, passive: true });
$("connect").addEventListener("focusin", warm, { once: true, passive: true });
$("open-files").addEventListener("pointerdown", warm, { once: true, passive: true });
$("open-files").addEventListener("click", (event) => {
	event.preventDefault();
	$("connect").scrollIntoView({ behavior: "smooth", block: "center" });
	$("pasted").focus({ preventScroll: true });
});


let copyReset;
$("install-copy").addEventListener("click", async () => {
	const code = $("install-command");
	const button = $("install-copy");
	try {
		await navigator.clipboard.writeText(code.textContent);
		button.textContent = "Copied";
	} catch {
		const range = document.createRange();
		range.selectNodeContents(code);
		const selection = getSelection();
		selection?.removeAllRanges();
		selection?.addRange(range);
		button.textContent = "Selected";
	}
	clearTimeout(copyReset);
	copyReset = setTimeout(() => (button.textContent = "Copy"), 2000);
});

// The link is taken out of the address at once, so it isn't left on show or
// kept as this page's address in the tab's history.
const link = linked(location.hash);
if (location.hash) history.replaceState(null, "", location.pathname + location.search);
if (link) run(async () => (await loadBrowser()).follow(link));
// what Stay Signed In kept in this browser, before it was taken out: nothing
// reads it now, so it goes
globalThis.indexedDB?.deleteDatabase("omacloud");
// another link followed in this same tab: start afresh with it
addEventListener("hashchange", () => linked(location.hash) && location.reload());
