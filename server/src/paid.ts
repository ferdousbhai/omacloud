// What omacloud.computer does for an account that asks, and the one place
// this site keeps anything. An account here is a key one of its computers
// made (this knows only its hash, `id`).
//
// - For anyone, free: a passkey opens their files in a browser on any device
//   (`/api/passkeys`). This keeps what the browser sealed with the passkey,
//   when its owner chose to leave it here, and hands it back to whoever
//   proves the passkey. It can't open it.
// - For a subscriber (a key Stripe says is paid for): their connector for
//   agents runs in Omacloud's Cloudflare account, not their own
//   (`/api/connectors`). Its settings hold their keys sealed under the
//   connector's passphrase, which never comes here: see connector/oauth.js.
//
// - For a subscriber on a plan with storage, once the site is given the
//   means (`buckets`): a bucket of their own in Omacloud's Cloudflare
//   account and its key, handed to their computer once (`/api/storage`,
//   storage.ts). It holds what only their computers can decrypt, and is
//   deleted when the subscription ends.
//
// No email, name or cookie: Stripe holds who paid, this holds that an id did.

import { type Cloud, deployConnector, removeConnector } from "./hosting.ts";
import { type Buckets, dropBucket, dropKey, emptyBucket, endpoint, makeBucket, makeKey, usage } from "./storage.ts";

export interface Subscriber {
	id: string;
	customer: string;
	subscription: string;
	status: string;
	until: number;
	// which of PLANS; absent on one from before there were several
	plan?: string;
}
// A subscriber's bucket here: its name and its key's id (never the secret).
// `ended` is when the subscription did, 0 while it runs: the key is gone
// from then, and the bucket once R2 has emptied it.
export interface Storage {
	subscriber: string;
	bucket: string;
	key: string;
	// the key before this one, which still works: computers that hold it
	// aren't cut off by one set up again from the recovery code
	previous?: string | null;
	ended: number;
	// the account in the bucket (its root's public key) and this account's
	// key here, sealed so only the recovery code opens it: what someone with
	// that code and no computer left gets back in with
	account?: string | null;
	sealed?: string | null;
}
export interface Connector {
	subscriber: string;
	name: string;
	script: string;
	url: string;
}
export interface Passkey {
	credential: string;
	subscriber: string;
	public_key: string;
	alg: number;
	sealed: string;
}

// What's kept, however it's kept (D1 when deployed; a map in tests).
export interface Store {
	subscriber(id: string): Promise<Subscriber | null>;
	bySubscription(subscription: string): Promise<Subscriber | null>;
	putSubscriber(s: Subscriber): Promise<void>;
	connectors(id: string): Promise<Connector[]>;
	putConnector(c: Connector): Promise<void>;
	dropConnector(id: string, name: string): Promise<void>;
	passkey(credential: string): Promise<Passkey | null>;
	passkeyCount(id: string): Promise<number>;
	putPasskey(p: Passkey): Promise<void>;
	dropPasskeys(id: string, credential?: string): Promise<void>;
	storage(id: string): Promise<Storage | null>;
	storageOf(account: string): Promise<Storage | null>;
	endedStorage(): Promise<Storage[]>;
	putStorage(s: Storage): Promise<void>;
	/** Forget a subscriber's storage, if it ended: never storage in use. */
	dropStorage(id: string): Promise<void>;
}

export interface Paid {
	store: Store;
	site: string;
	stripeKey: string;
	stripeWebhookSecret: string;
	stripeProduct: string;
	// signs passkey challenges
	secret: string;
	cloud: Cloud;
	// the means to make buckets; without it no plan with storage is sold
	buckets?: Buckets;
	fetch: typeof fetch;
	now: () => number;
}

// What's sold, a month: storage, `bytes` of it, priced to cover R2's with
// room over, and Omacloud running the connector for agents with it.
// `connector` (the connector alone, $4) is sold no more and kept for a
// subscription that has it.
const PLANS: Record<string, { cents: number; bytes: number; sold: boolean }> = {
	"100gb": { cents: 399, bytes: 100e9, sold: true },
	"500gb": { cents: 999, bytes: 500e9, sold: true },
	connector: { cents: 400, bytes: 0, sold: false },
};
const sold = (plan: unknown): plan is string => typeof plan === "string" && plan in PLANS && PLANS[plan].sold;
const planOf = (s: Subscriber | null) => PLANS[s?.plan ?? "connector"] ?? PLANS.connector;
// said where the paying is done: what ends with the subscription
const WITH_STORAGE =
	"Your files are kept in storage Omacloud runs for you, encrypted so only your computers can read them. When the subscription ends, that storage is deleted: before you end it, `omacloud export --to` copies everything to storage of your own.";
const MOST_CONNECTORS = 5;
// few: nothing is paid for these, and a person has only so many devices
const MOST_PASSKEYS = 5;
// a Worker's secret is at most 5 KB
const MOST_SETTINGS = 5000;
const MOST_SEALED = 8192;
const CHALLENGE_VALID = 300;

const utf8 = new TextEncoder();
const hex = (bytes: ArrayBuffer | Uint8Array) => [...new Uint8Array(bytes as ArrayBuffer)].map((b) => b.toString(16).padStart(2, "0")).join("");
const encode = (bytes: ArrayBuffer | Uint8Array) =>
	btoa(String.fromCharCode(...new Uint8Array(bytes as ArrayBuffer)))
		.replace(/\+/g, "-")
		.replace(/\//g, "_")
		.replace(/=+$/, "");
const decode = (words: string) => Uint8Array.from(atob(words.replace(/-/g, "+").replace(/_/g, "/")), (c) => c.charCodeAt(0));
const sha256 = (bytes: Uint8Array) => crypto.subtle.digest("SHA-256", bytes as BufferSource);

const json = (body: unknown, status = 200) =>
	new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json", "cache-control": "no-store" } });
const refuse = (status: number, code: string, message: string) => json({ error: { code, message } }, status);

function same(a: string, b: string): boolean {
	if (a.length !== b.length) return false;
	let differ = 0;
	for (let i = 0; i < a.length; i++) differ |= a.charCodeAt(i) ^ b.charCodeAt(i);
	return differ === 0;
}

async function hmac(secret: string, words: string): Promise<string> {
	const key = await crypto.subtle.importKey("raw", utf8.encode(secret), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
	return hex(await crypto.subtle.sign("HMAC", key, utf8.encode(words)));
}

// Whether a subscriber's standing still gets them the service: Stripe keeps
// trying a failed payment for a while (`past_due`) before it gives up.
const active = (s: Subscriber | null): s is Subscriber => !!s && ["active", "trialing", "past_due"].includes(s.status);

// The id of the subscriber a request's key names, if it carries one.
async function who(req: Request): Promise<string | null> {
	const key = req.headers.get("authorization")?.match(/^Bearer\s+([0-9a-f]{64})$/)?.[1];
	return key ? hex(await sha256(utf8.encode(key))) : null;
}

// Ask Stripe: with `params` it's told something (POST), without it's asked (GET).
async function stripe(p: Paid, path: string, params?: Record<string, string>): Promise<Record<string, any>> {
	const response = await p.fetch(`https://api.stripe.com/v1/${path}`, {
		method: params ? "POST" : "GET",
		headers: { authorization: `Bearer ${p.stripeKey}`, ...(params ? { "content-type": "application/x-www-form-urlencoded" } : {}) },
		body: params ? new URLSearchParams(params) : undefined,
	});
	const said = (await response.json().catch(() => null)) as Record<string, unknown> | null;
	if (!response.ok || !said) throw new Error(`Stripe refused ${path}: ${(said?.error as { message?: string })?.message ?? response.status}`);
	return said;
}

// A subscriber who stopped paying keeps nothing running here. (Their
// passkeys stay: those were never what the subscription was for.)
async function end(p: Paid, id: string): Promise<void> {
	const [connectors, kept] = await Promise.all([p.store.connectors(id), p.store.storage(id)]);
	await Promise.all([
		...connectors.map(async (c) => {
			await removeConnector(p.cloud, p.fetch, c.script);
			await p.store.dropConnector(id, c.name);
		}),
		// their bucket: the key is taken back now and R2 told to empty it; the
		// bucket itself goes once it's empty (`sweep`)
		kept && !kept.ended && p.buckets
			? (async () => {
					const buckets = p.buckets!;
					await Promise.all([
						dropKey(buckets, p.fetch, kept.key),
						kept.previous ? dropKey(buckets, p.fetch, kept.previous) : undefined,
						emptyBucket(buckets, p.fetch, kept.bucket),
					]);
					await p.store.putStorage({ ...kept, previous: null, ended: p.now() });
				})()
			: undefined,
	]);
}

// Delete the buckets of ended subscriptions that R2 has emptied by now. Run
// whenever Stripe says something, which is often enough: an empty bucket
// costs nothing while it waits. A subscriber who is back (their checkout is
// often the very thing Stripe just said) keeps the bucket their computers are
// handed: each is asked again just before, and only an ended row is dropped.
async function sweep(p: Paid): Promise<void> {
	if (!p.buckets) return;
	const buckets = p.buckets;
	await Promise.all(
		(await p.store.endedStorage()).map(async (kept) => {
			const [now, who] = await Promise.all([p.store.storage(kept.subscriber), p.store.subscriber(kept.subscriber)]);
			if (!now?.ended || active(who)) return;
			if (await dropBucket(buckets, p.fetch, kept.bucket)) await p.store.dropStorage(kept.subscriber);
		}),
	);
}

// What Stripe tells this about a subscription, checked to be Stripe's
// (https://docs.stripe.com/webhooks#verify-manually).
async function webhook(p: Paid, req: Request): Promise<Response> {
	const body = await req.text();
	const header = req.headers.get("stripe-signature") ?? "";
	const at = header.match(/(?:^|,)\s*t=(\d+)/)?.[1] ?? "";
	const given = [...header.matchAll(/(?:^|,)\s*v1=([0-9a-f]+)/g)].map((m) => m[1]);
	const expected = await hmac(p.stripeWebhookSecret, `${at}.${body}`);
	if (!at || Math.abs(p.now() - Number(at)) > 300 || !given.some((g) => same(g, expected))) return refuse(400, "not_stripe", "this isn't signed by Stripe");
	const event = JSON.parse(body) as { type: string; data: { object: Record<string, any> } };
	const o = event.data.object;
	if (event.type === "checkout.session.completed" && /^[0-9a-f]{64}$/.test(o.client_reference_id ?? "") && o.subscription) {
		const was = await p.store.subscriber(o.client_reference_id);
		const plan = typeof o.metadata?.plan === "string" && o.metadata.plan in PLANS ? o.metadata.plan : "connector";
		const until = was && was.subscription === String(o.subscription) ? was.until : 0;
		await p.store.putSubscriber({ id: o.client_reference_id, customer: String(o.customer), subscription: String(o.subscription), status: "active", until, plan });
	}
	if (event.type === "customer.subscription.updated" || event.type === "customer.subscription.deleted") {
		const subId = String(o.id);
		const bySub = await p.store.bySubscription(subId);
		const s = bySub ?? (o.metadata?.subscriber ? await p.store.subscriber(o.metadata.subscriber) : null);
		// Never let a stale webhook for an older subscription overwrite or tear down a newer active one.
		if (s && (bySub || !s.subscription || s.subscription === subId || !active(s))) {
			const status = event.type.endsWith("deleted") ? "canceled" : String(o.status);
			const until = Number(o.current_period_end ?? o.items?.data?.[0]?.current_period_end ?? s.until);
			const plan = typeof o.metadata?.plan === "string" && o.metadata.plan in PLANS ? o.metadata.plan : s.plan;
			const now = { ...s, subscription: subId, status, until, plan };
			await p.store.putSubscriber(now);
			if (!active(now)) await end(p, s.id);
		}
	}
	await sweep(p);
	return json({ received: true });
}

const challengeFor = async (p: Paid, exp: number, nonce: string) => `${exp}.${nonce}.${await hmac(p.secret, `passkey challenge ${exp}.${nonce}`)}`;

// A passkey's proof (WebAuthn's assertion) checked against the key kept at
// its registration: that it answers this site's own fresh challenge, here.
async function proves(p: Paid, key: Passkey, proof: { authenticator_data: string; client_data: string; signature: string }): Promise<boolean> {
	try {
		const clientBytes = decode(proof.client_data);
		const client = JSON.parse(new TextDecoder().decode(clientBytes)) as { type: string; challenge: string; origin: string };
		const [exp, nonce, mark] = new TextDecoder().decode(decode(client.challenge)).split(".");
		const siteUrl = new URL(p.site);
		if (client.type !== "webauthn.get" || client.origin !== siteUrl.origin) return false;
		if (Number(exp) < p.now()) return false;
		const auth = decode(proof.authenticator_data);
		if (auth.length < 37 || (auth[32] & 0x05) !== 0x05) return false;
		const [expectedChallenge, siteHash, clientHash] = await Promise.all([
			challengeFor(p, Number(exp), nonce),
			sha256(utf8.encode(siteUrl.hostname)),
			sha256(clientBytes),
		]);
		// the site it's for, and that someone was there and checked (UP, UV)
		if (!same(expectedChallenge, `${exp}.${nonce}.${mark}`) || !same(hex(auth.subarray(0, 32)), hex(siteHash))) return false;
		const signedOver = new Uint8Array([...auth, ...new Uint8Array(clientHash)]);
		let signature = decode(proof.signature);
		const spki = decode(key.public_key);
		if (key.alg === -7) {
			// ECDSA comes as DER (two integers); WebCrypto takes them side by side
			const part = (at: number) => {
				const length = signature[at + 1];
				const digits = signature.subarray(at + 2, at + 2 + length);
				const trimmed = digits.length > 32 ? digits.subarray(digits.length - 32) : digits;
				const padded = new Uint8Array(32);
				padded.set(trimmed, 32 - trimmed.length);
				return { padded, next: at + 2 + length };
			};
			const r = part(signature[1] & 0x80 ? 2 + (signature[1] & 0x7f) : 2);
			const s = part(r.next);
			signature = new Uint8Array([...r.padded, ...s.padded]);
			const k = await crypto.subtle.importKey("spki", spki as BufferSource, { name: "ECDSA", namedCurve: "P-256" }, false, ["verify"]);
			return await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-256" }, k, signature as BufferSource, signedOver as BufferSource);
		}
		if (key.alg === -257) {
			const k = await crypto.subtle.importKey("spki", spki as BufferSource, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, false, ["verify"]);
			return await crypto.subtle.verify("RSASSA-PKCS1-v1_5", k, signature as BufferSource, signedOver as BufferSource);
		}
		return false;
	} catch {
		return false;
	}
}

const b64url = (v: unknown, most: number): v is string => typeof v === "string" && v.length > 0 && v.length <= most && /^[A-Za-z0-9_-]+$/.test(v);

// What the site does for an account, by address; `null` if the request isn't for one of them.
export async function paid(p: Paid, req: Request): Promise<Response | null> {
	const url = new URL(req.url);
	const path = url.pathname;
	const subscribing = path.match(/^\/subscribe\/([0-9a-f]{64})$/);
	if (subscribing && req.method === "GET") {
		const id = subscribing[1];
		if (active(await p.store.subscriber(id))) return Response.redirect(`${p.site}/subscribed`, 303);
		const plan = url.searchParams.get("plan") ?? "100gb";
		// storage is sold only where there are the means to give it
		if (!sold(plan) || !p.buckets) return refuse(404, "no_plan", "there's no such plan");
		const session = await stripe(p, "checkout/sessions", {
			mode: "subscription",
			// the price is said here, not kept at Stripe: one place to change it
			"line_items[0][price_data][product]": p.stripeProduct,
			"line_items[0][price_data][currency]": "usd",
			"line_items[0][price_data][unit_amount]": String(PLANS[plan].cents),
			"line_items[0][price_data][recurring][interval]": "month",
			"line_items[0][quantity]": "1",
			client_reference_id: id,
			"subscription_data[metadata][subscriber]": id,
			"metadata[plan]": plan,
			success_url: `${p.site}/subscribed?plan=${plan}`,
			cancel_url: `${p.site}/`,
			"custom_text[submit][message]": WITH_STORAGE,
			// a code of Stripe's making (Product catalog, Coupons) takes the
			// price off, and then no card is asked for
			allow_promotion_codes: "true",
			payment_method_collection: "if_required",
		});
		return Response.redirect(String(session.url), 303);
	}
	if (!path.startsWith("/api/")) return null;
	if (path === "/api/stripe" && req.method === "POST") return webhook(p, req);

	if (path === "/api/passkeys/challenge" && req.method === "POST") {
		const challenge = await challengeFor(p, p.now() + CHALLENGE_VALID, hex(crypto.getRandomValues(new Uint8Array(16))));
		return json({ challenge: encode(utf8.encode(challenge)) });
	}
	if (path === "/api/passkeys/open" && req.method === "POST") {
		const asked = (await req.json().catch(() => ({}))) as Record<string, string>;
		const key = b64url(asked.credential, 1400) ? await p.store.passkey(asked.credential) : null;
		// one answer for every way of not getting in
		const no = () => refuse(403, "not_signed_in", "this passkey doesn't open an account here");
		if (!key || !(await proves(p, key, asked as never))) return no();
		return json({ sealed: key.sealed });
	}

	// what a recovery code gets back in with: this account's key here, as
	// its computer sealed it. Asked for by the account in the bucket, which
	// the code gives; only the code opens it.
	const lost = path.match(/^\/api\/recovery\/([0-9a-f]{64})$/);
	if (lost && req.method === "GET") {
		const kept = await p.store.storageOf(lost[1]);
		return kept?.sealed && !kept.ended ? json({ sealed: kept.sealed }) : refuse(404, "not_found", "no storage here is that account's");
	}

	const id = await who(req);
	if (!id) return refuse(401, "no_key", "this needs the account's key");
	if (path === "/api/subscription" && req.method === "GET") {
		const [subscriber, connectors, passkeys] = await Promise.all([p.store.subscriber(id), p.store.connectors(id), p.store.passkeyCount(id)]);
		return json({
			active: active(subscriber),
			status: subscriber?.status ?? "none",
			until: subscriber?.until ?? 0,
			plan: active(subscriber) ? (subscriber.plan ?? "connector") : "none",
			storage: active(subscriber) ? planOf(subscriber).bytes : 0,
			connectors: connectors.map((c) => ({ name: c.name, url: c.url })),
			passkeys,
		});
	}
	// another plan, on the subscription there is: Stripe charges or credits
	// the difference for the rest of the month (its proration), and the new
	// price from the next. Never to less storage than is in use, and never
	// off storage that holds something: that's ending it, which says what goes.
	if (path === "/api/plan" && req.method === "POST") {
		const [subscriber, kept, asked] = await Promise.all([
			p.store.subscriber(id),
			p.store.storage(id),
			req.json().catch(() => ({})) as Promise<Record<string, unknown>>,
		]);
		if (!active(subscriber)) return refuse(402, "not_subscribed", "there's no subscription to change: `omacloud subscribe`");
		const plan = sold(asked.plan) ? asked.plan : null;
		if (!plan || !p.buckets) return refuse(404, "no_plan", "there's no such plan");
		if (plan === (subscriber.plan ?? "connector")) return json({ plan, changed: false });
		if (kept && !kept.ended) {
			const held = await usage(p.buckets, p.fetch, kept.bucket, p.now());
			if (held.bytes > PLANS[plan].bytes) {
				return refuse(409, "too_full", `the storage holds ${Math.ceil(held.bytes / 1e9)} GB, more than that plan's`);
			}
		}
		const now = await stripe(p, `subscriptions/${subscriber.subscription}`);
		const item = now.items?.data?.[0]?.id;
		if (typeof item !== "string") throw new Error("Stripe named no item on the subscription");
		await stripe(p, `subscriptions/${subscriber.subscription}`, {
			"items[0][id]": item,
			"items[0][price_data][product]": p.stripeProduct,
			"items[0][price_data][currency]": "usd",
			"items[0][price_data][unit_amount]": String(PLANS[plan].cents),
			"items[0][price_data][recurring][interval]": "month",
			"metadata[subscriber]": id,
			"metadata[plan]": plan,
		});
		await p.store.putSubscriber({ ...subscriber, plan });
		return json({ plan, changed: true, cents: PLANS[plan].cents, storage: PLANS[plan].bytes });
	}
	if (path === "/api/portal" && req.method === "POST") {
		const subscriber = await p.store.subscriber(id);
		if (!subscriber) return refuse(402, "not_subscribed", "there's no subscription to manage");
		const session = await stripe(p, "billing_portal/sessions", { customer: subscriber.customer, return_url: `${p.site}/` });
		return json({ url: session.url });
	}
	// the subscriber's bucket: made the first time it's asked for, with its
	// key, which is given this once and kept nowhere here. Asked again, the
	// key is made anew and the old one taken back: for a computer set up
	// again from the recovery code, with no other left to give it the key.
	if (path === "/api/storage" && p.buckets) {
		const [subscriber, kept] = await Promise.all([p.store.subscriber(id), p.store.storage(id)]);
		const quota = planOf(subscriber).bytes;
		if (!active(subscriber) || !quota) return refuse(402, "no_storage", "this needs a plan with storage: `omacloud subscribe`");
		if (req.method === "GET") {
			// how full it is, for the computers to stop at the plan's size
			// (they are trusted to: the key itself has no limit), and how
			// many requests it took this month, to see what an account costs
			const held = kept && !kept.ended ? await usage(p.buckets, p.fetch, kept.bucket, p.now()) : { bytes: 0, requests: 0 };
			return json({ bucket: kept?.bucket ?? null, endpoint: endpoint(p.buckets), quota, used: held.bytes, requests: held.requests });
		}
		if (req.method === "POST") {
			const bucket = kept?.bucket ?? `omacloud-${id.slice(0, 32)}`;
			await makeBucket(p.buckets, p.fetch, bucket, new URL(p.site).origin);
			const key = await makeKey(p.buckets, p.fetch, bucket);
			const live = kept && !kept.ended ? kept : null;
			await p.store.putStorage({ subscriber: id, bucket, key: key.id, previous: live?.key ?? null, ended: 0, account: live?.account ?? null, sealed: live?.sealed ?? null });
			// the key before the last goes; the last still works (one that
			// ended had its keys taken back then)
			if (live?.previous) await dropKey(p.buckets, p.fetch, live.previous);
			return json({ bucket, endpoint: endpoint(p.buckets), region: "auto", access_key_id: key.id, secret_access_key: key.secret, quota });
		}
	}
	if (path === "/api/recovery" && req.method === "PUT" && p.buckets) {
		const [subscriber, kept, asked] = await Promise.all([
			p.store.subscriber(id),
			p.store.storage(id),
			req.json().catch(() => ({})) as Promise<Record<string, unknown>>,
		]);
		if (!active(subscriber) || !kept || kept.ended) return refuse(402, "no_storage", "this needs storage here: `omacloud init --provider omacloud`");
		if (typeof asked.account !== "string" || !/^[0-9a-f]{64}$/.test(asked.account) || !b64url(asked.sealed, 2048)) {
			return refuse(400, "bad_recovery", "the account's id and this key, sealed");
		}
		const other = await p.store.storageOf(asked.account);
		if (other && other.subscriber !== id) return refuse(409, "taken", "that account's storage is another subscription's");
		await p.store.putStorage({ ...kept, account: asked.account, sealed: asked.sealed });
		return json({ kept: true });
	}
	// taking things away needs no subscription: what ended may still be there
	const connector = path.match(/^\/api\/connectors\/([a-z0-9-]{1,40})$/);
	if (connector && req.method === "DELETE") {
		const found = (await p.store.connectors(id)).find((c) => c.name === connector[1]);
		if (found) {
			await removeConnector(p.cloud, p.fetch, found.script);
			await p.store.dropConnector(id, found.name);
		}
		return json({ removed: connector[1] });
	}
	const passkey = path.match(/^\/api\/passkeys(?:\/([A-Za-z0-9_-]{1,1400}))?$/);
	if (passkey && req.method === "DELETE") {
		await p.store.dropPasskeys(id, passkey[1]);
		return json({ removed: true });
	}
	if (passkey && !passkey[1] && req.method === "POST") {
		const asked = (await req.json().catch(() => ({}))) as Record<string, unknown>;
		if (!b64url(asked.credential, 1400) || !b64url(asked.public_key, 1000) || !b64url(asked.sealed, MOST_SEALED) || (asked.alg !== -7 && asked.alg !== -257)) {
			return refuse(400, "bad_passkey", "a passkey's id, its public key and what it sealed");
		}
		const [held, count] = await Promise.all([p.store.passkey(asked.credential), p.store.passkeyCount(id)]);
		if (held && held.subscriber !== id) return refuse(409, "taken", "this passkey is another account's");
		if (!held && count >= MOST_PASSKEYS) return refuse(409, "too_many", `an account keeps at most ${MOST_PASSKEYS} passkeys here`);
		await p.store.putPasskey({ credential: asked.credential, subscriber: id, public_key: asked.public_key, alg: asked.alg, sealed: asked.sealed });
		return json({ kept: true });
	}

	if (connector && req.method === "PUT") {
		const [subscriber, known, settings] = await Promise.all([p.store.subscriber(id), p.store.connectors(id), req.text()]);
		if (!active(subscriber)) return refuse(402, "not_subscribed", "this needs a subscription: `omacloud subscribe`");
		let said: Record<string, unknown>;
		try {
			said = JSON.parse(settings);
		} catch {
			return refuse(400, "bad_settings", "a connector's settings are JSON");
		}
		// only settings whose keys are sealed: this never holds one it could open
		if (settings.length > MOST_SETTINGS || typeof said.sealed !== "string" || "storage" in said || "key" in said || "upload" in said) {
			return refuse(400, "bad_settings", "a connector's settings hold its keys sealed, and nothing else of them");
		}
		if (known.length >= MOST_CONNECTORS && !known.some((c) => c.name === connector[1])) return refuse(409, "too_many", `a subscription runs at most ${MOST_CONNECTORS} connectors`);
		const script = `oc-${id.slice(0, 16)}-${connector[1]}`;
		const address = await deployConnector(p.cloud, p.fetch, script, settings);
		await p.store.putConnector({ subscriber: id, name: connector[1], script, url: address });
		return json({ url: address });
	}
	return refuse(404, "not_found", "nothing is here");
}

// Track D1 schema creation once per Worker isolate (plain boolean, never a
// cross-request Promise) so warm API requests skip DDL round-trips.
let schemaReady = false;

// The store in D1. Its tables are made by the first request that needs them.
export function d1Store(db: D1Database): Store {
	let ready: Promise<unknown> | undefined;
	const made = () => {
		if (schemaReady) return Promise.resolve();
		return (ready ??= db
			.batch([
				db.prepare("CREATE TABLE IF NOT EXISTS subscribers (id TEXT PRIMARY KEY, customer TEXT NOT NULL, subscription TEXT NOT NULL, status TEXT NOT NULL, until INTEGER NOT NULL, plan TEXT)"),
				db.prepare("CREATE INDEX IF NOT EXISTS subscribers_subscription ON subscribers (subscription)"),
				db.prepare("CREATE TABLE IF NOT EXISTS connectors (subscriber TEXT NOT NULL, name TEXT NOT NULL, script TEXT NOT NULL, url TEXT NOT NULL, PRIMARY KEY (subscriber, name))"),
				db.prepare("CREATE TABLE IF NOT EXISTS passkeys (credential TEXT PRIMARY KEY, subscriber TEXT NOT NULL, public_key TEXT NOT NULL, alg INTEGER NOT NULL, sealed TEXT NOT NULL)"),
				db.prepare("CREATE INDEX IF NOT EXISTS passkeys_subscriber ON passkeys (subscriber)"),
				db.prepare("CREATE TABLE IF NOT EXISTS storage (subscriber TEXT PRIMARY KEY, bucket TEXT NOT NULL, key TEXT NOT NULL, previous TEXT, ended INTEGER NOT NULL, account TEXT, sealed TEXT)"),
				db.prepare("CREATE INDEX IF NOT EXISTS storage_account ON storage (account)"),
				db.prepare("CREATE INDEX IF NOT EXISTS storage_ended ON storage (ended) WHERE ended > 0"),
			])
			.then(() =>
				// added after the table was: one that has it already says so
				db
					.prepare("ALTER TABLE subscribers ADD COLUMN plan TEXT")
					.run()
					.catch(() => undefined),
			)
			.then(() => {
				schemaReady = true;
			})
			.catch((err) => {
				ready = undefined;
				throw err;
			}));
	};
	const one = async <T>(sql: string, ...args: unknown[]) => (await made(), await db.prepare(sql).bind(...args).first<T>());
	const all = async <T>(sql: string, ...args: unknown[]) => (await made(), (await db.prepare(sql).bind(...args).all<T>()).results);
	const run = async (sql: string, ...args: unknown[]) => void (await made(), await db.prepare(sql).bind(...args).run());
	return {
		subscriber: (id) => one<Subscriber>("SELECT id, customer, subscription, status, until, plan FROM subscribers WHERE id = ?", id),
		bySubscription: (s) => one<Subscriber>("SELECT id, customer, subscription, status, until, plan FROM subscribers WHERE subscription = ?", s),
		putSubscriber: (s) => run("INSERT OR REPLACE INTO subscribers (id, customer, subscription, status, until, plan) VALUES (?, ?, ?, ?, ?, ?)", s.id, s.customer, s.subscription, s.status, s.until, s.plan ?? null),
		connectors: (id) => all<Connector>("SELECT subscriber, name, script, url FROM connectors WHERE subscriber = ? ORDER BY name", id),
		putConnector: (c) => run("INSERT OR REPLACE INTO connectors (subscriber, name, script, url) VALUES (?, ?, ?, ?)", c.subscriber, c.name, c.script, c.url),
		dropConnector: (id, name) => run("DELETE FROM connectors WHERE subscriber = ? AND name = ?", id, name),
		passkey: (c) => one<Passkey>("SELECT credential, subscriber, public_key, alg, sealed FROM passkeys WHERE credential = ?", c),
		passkeyCount: async (id) => (await one<{ n: number }>("SELECT COUNT(*) AS n FROM passkeys WHERE subscriber = ?", id))?.n ?? 0,
		putPasskey: (k) => run("INSERT OR REPLACE INTO passkeys (credential, subscriber, public_key, alg, sealed) VALUES (?, ?, ?, ?, ?)", k.credential, k.subscriber, k.public_key, k.alg, k.sealed),
		dropPasskeys: (id, credential) =>
			credential ? run("DELETE FROM passkeys WHERE subscriber = ? AND credential = ?", id, credential) : run("DELETE FROM passkeys WHERE subscriber = ?", id),
		storage: (id) => one<Storage>("SELECT subscriber, bucket, key, previous, ended, account, sealed FROM storage WHERE subscriber = ?", id),
		endedStorage: () => all<Storage>("SELECT subscriber, bucket, key, previous, ended, account, sealed FROM storage WHERE ended > 0"),
		storageOf: (account) => one<Storage>("SELECT subscriber, bucket, key, previous, ended, account, sealed FROM storage WHERE account = ?", account),
		putStorage: (s) =>
			run(
				"INSERT OR REPLACE INTO storage (subscriber, bucket, key, previous, ended, account, sealed) VALUES (?, ?, ?, ?, ?, ?, ?)",
				s.subscriber,
				s.bucket,
				s.key,
				s.previous ?? null,
				s.ended,
				s.account ?? null,
				s.sealed ?? null,
			),
		dropStorage: (id) => run("DELETE FROM storage WHERE subscriber = ? AND ended > 0", id),
	};
}
