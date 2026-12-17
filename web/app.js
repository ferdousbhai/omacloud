// Omacloud in a browser: lightweight sign-in entry. The file browser,
// storage clients, and WebAssembly reader load only when opening an account.

import { ambient } from "./ambient.js";
import { linked, pasted, recoveryCode } from "./paste.js";
import { clearSavedSession, hasSavedSession, unlockSessionWithPin } from "./session.js";
import { prefetch } from "./wasm.js";

const $ = (id) => document.getElementById(id);
const status = (words) => ($("signin-status").textContent = words);
const sheet = $("unlock");
const stopAmbient = ambient($("ambient"));

// Whatever is said about opening is seen, whoever says it (browser.js too):
// the sheet comes up with it.
new MutationObserver(() => $("signin-status").textContent && !$("signin").hidden && !sheet.open && sheet.showModal()).observe($("signin-status"), {
	childList: true,
});

// the file browser, and the WebAssembly it decrypts with, side by side
let browserMod;
const loadBrowser = () => {
	prefetch();
	return (browserMod ??= import("./browser.js").catch((e) => {
		browserMod = undefined;
		throw e;
	}));
};

// `words` are said at once: the file browser may take a moment to come in
// and say more.
async function run(words, work) {
	status(words);
	try {
		await work();
		// the vault is open: the first screen's sheet and weather are done
		sheet.close();
		stopAmbient();
	} catch (e) {
		status(e.message);
	}
}

// one opening at a time: a paste fires more than one input event
let opening = false;
async function openAccount(found) {
	if (opening) return;
	opening = true;
	try {
		await run("Opening…", async () => (await loadBrowser()).connectAccount(found));
	} finally {
		opening = false;
	}
}

async function openRecovery(code) {
	if (opening) return;
	opening = true;
	try {
		await run("Opening with recovery code…", async () => (await loadBrowser()).openRecoveryCode(code));
	} finally {
		opening = false;
	}
}

const fill = (form, found) => {
	for (const [name, value] of Object.entries(found)) if (form.elements[name]) form.elements[name].value = value || "";
};

function handleCode(text) {
	const rec = recoveryCode(text);
	if (rec) {
		loadBrowser();
		return openRecovery(rec);
	}
	const found = pasted(text);
	const form = $("connect");
	if (!found) {
		status(text ? "Paste a web code from omacloud web-code, or your 28-character recovery code." : "");
		return;
	}
	fill(form, found);
	loadBrowser();
	// a full code has nothing more to enter: open it
	const unlocks = found.master || found.password;
	if (found.dropbox || found.gdrive) {
		return unlocks
			? openAccount(found)
			: status(`Found your ${found.dropbox ? "Dropbox" : "Google Drive"}, but the password is missing. Paste the full code.`);
	}
	if (found.endpoint && found.bucket && found.key && found.secret && unlocks) return openAccount(found);
	status(`Found ${found.bucket}, but its key or the password is missing. Paste the full code.`);
}

$("pasted").addEventListener("input", (event) => handleCode(event.target.value.trim()));

// Pasting a web code or recovery code anywhere on the landing page opens the vault directly.
document.addEventListener("paste", (event) => {
	if ($("signin").hidden || event.target.closest("input, textarea")) return;
	const text = event.clipboardData?.getData("text")?.trim();
	if (!text || (!pasted(text) && !recoveryCode(text))) return;
	event.preventDefault();
	$("pasted").value = text;
	handleCode(text);
});

// a field left empty while they're folded away: show them
$("connect").addEventListener("invalid", () => ($("byhand").open = true), true);
$("connect").addEventListener("submit", (event) => {
	event.preventDefault();
	const raw = $("pasted").value.trim();
	const rec = recoveryCode(raw);
	if (rec) return openRecovery(rec);
	const code = pasted(raw);
	// by hand, every field is needed; a code may hold what no field does (the
	// repository's key, a Dropbox)
	if (!code && !event.target.reportValidity()) return;
	// the fields, typed or filled from a paste, over what a paste said that
	// no field holds (a Dropbox)
	const typed = [...new FormData(event.target)]
		.map(([name, value]) => [name, name === "password" ? value : value.trim()])
		.filter(([, value]) => value);
	openAccount({ ...code, ...Object.fromEntries(typed) });
});

function refreshPinPanel() {
	const saved = hasSavedSession();
	$("pin-unlock").hidden = !saved;
	$("open-files").textContent = saved ? "Unlock files" : "Open files";
	if ($("mobile-open")) $("mobile-open").textContent = saved ? "Unlock my files" : "Open my files";
}
refreshPinPanel();

async function unlockWithPin() {
	const pin = $("unlock-pin").value;
	if (!pin) return status("Enter your PIN.");
	if (opening) return;
	opening = true;
	try {
		await run("Unlocking…", async () => {
			const session = await unlockSessionWithPin(pin);
			$("unlock-pin").value = "";
			await (await loadBrowser()).connectAccount(session.found, session.upload);
		});
	} finally {
		opening = false;
	}
}
$("pin-open").addEventListener("click", unlockWithPin);
$("unlock-pin").addEventListener("keydown", (e) => {
	if (e.key === "Enter") (e.preventDefault(), unlockWithPin());
});
$("pin-forget").addEventListener("click", () => {
	clearSavedSession();
	$("unlock-pin").value = "";
	refreshPinPanel();
	status("Saved session removed from this device.");
	$("pasted").focus();
});

// Warm the browser module on first sign-in interaction so a click is instant.
const warm = () => void loadBrowser();
$("connect").addEventListener("pointerdown", warm, { once: true, passive: true });
$("connect").addEventListener("focusin", warm, { once: true, passive: true });
$("open-files").addEventListener("pointerdown", warm, { once: true, passive: true });
$("mobile-open")?.addEventListener("pointerdown", warm, { once: true, passive: true });
const openSheet = () => {
	refreshPinPanel();
	sheet.showModal();
	if (hasSavedSession()) $("unlock-pin").focus();
	else $("pasted").focus();
};
$("open-files").addEventListener("click", openSheet);
$("mobile-open")?.addEventListener("click", openSheet);
$("unlock-close").addEventListener("click", () => sheet.close());
// a press beside the sheet closes it
sheet.addEventListener("pointerdown", ({ clientX: x, clientY: y }) => {
	const box = sheet.getBoundingClientRect();
	if (x < box.left || x > box.right || y < box.top || y > box.bottom) sheet.close();
});

let copyReset;
async function copyInstall() {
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
}
$("install-copy").addEventListener("click", copyInstall);
// the command itself copies too, unless part of it is being selected
$("install-command").addEventListener("click", () => String(getSelection()) || copyInstall());

// The link is taken out of the address at once, so it isn't left on show or
// kept as this page's address in the tab's history.
const link = linked(location.hash);
if (location.hash) history.replaceState(null, "", location.pathname + location.search);
if (link) run("Opening your link…", async () => (await loadBrowser()).follow(link));
else if (hasSavedSession() && matchMedia("(display-mode: standalone)").matches) openSheet();
// what Stay Signed In kept in this browser, before it was taken out: nothing
// reads it now, so it goes
globalThis.indexedDB?.deleteDatabase("omacloud");
// another link followed in this same tab: start afresh with it
addEventListener("hashchange", () => linked(location.hash) && location.reload());
