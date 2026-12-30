// What omacloud.computer does for an account that asks, and the one place
// this site keeps anything. An account here is a key one of its computers
// made (this knows only its hash, `id`).
//
// For any account that asks, once the site is given the means (`buckets`):
// a bucket of their own in Omacloud's Cloudflare account and its key, handed
// to their computer once (`/api/storage`, storage.ts). It holds what only
// their computers can decrypt: 1 GB free, more with a subscription (a key
// Stripe says is paid for). When a subscription ends, storage that holds
// more than the free 1 GB is deleted; the rest stays, free.
//
// No email, name or cookie: Stripe holds who paid, this holds that an id did.

import { type Buckets, dropBucket, dropKey, emptyBucket, endpoint, makeBucket, makeKey, usage } from "./storage.ts";

export interface Subscriber {
	id: string;
	customer: string;
	subscription: string;
	status: string;
	until: number;
	// which of PLANS; absent on one from before storage was sold, which has none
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
	// when the daily check took the keys of free storage that held well over
	// its quota, 0 otherwise: no key is handed out while it stays over
	overdrawn?: number;
	// `key` as a computer of the account left it here, signed and sealed to
	// the account's computers so only they open it: what a computer whose
	// key was taken back gets the newest with. A new key clears it.
	record?: string | null;
	// Unix timestamp when `key` was last issued/rotated, for rotation cooldown.
	rotated_at?: number;
}
// Storage in use, with the standing of the subscriber it's for, if any.
export type InUse = Storage & { status: string | null; plan: string | null };

// What's kept, however it's kept (D1 when deployed; a map in tests).
export interface Store {
	subscriber(id: string): Promise<Subscriber | null>;
	bySubscription(subscription: string): Promise<Subscriber | null>;
	putSubscriber(s: Subscriber): Promise<void>;
	storage(id: string): Promise<Storage | null>;
	storageOf(account: string): Promise<Storage | null>;
	storageByBucket?(bucket: string): Promise<Storage | null>;
	endedStorage(): Promise<Storage[]>;
	putStorage(s: Storage): Promise<void>;
	/** Atomically insert initial storage only if no row exists for this subscriber yet. */
	createStorage?(s: Storage): Promise<boolean>;
	/** Conditional CAS rotation: update storage only if `key`, `ended`, and `overdrawn` still match. */
	rotateStorage?(
		subscriber: string,
		expected: { key: string; ended: number; overdrawn: number },
		next: Storage,
	): Promise<boolean>;
	/** Forget a subscriber's storage, if it ended: never storage in use. */
	dropStorage(id: string): Promise<void>;
	/** Storage that hasn't ended and still has its keys. */
	inUse(): Promise<InUse[]>;
	/** How many free buckets the network `address` (its keyed hash) was given since `since`. */
	freeGiven(address: string, since: number): Promise<number>;
	/** How many free buckets were given across all networks since `since` (global R2 cap safeguard). */
	freeGivenTotal?(since: number): Promise<number>;
	noteFree(address: string, at: number): Promise<void>;
	/** Atomically reserve a free-bucket slot under both per-network and global daily caps. */
	reserveFree?(
		address: string,
		at: number,
		since: number,
		netLimit: number,
		globalLimit: number,
	): Promise<{ ok: true; token: string } | { ok: false; reason: "too_many" | "free_paused" }>;
	/** Release a previously reserved free-bucket slot when provisioning fails or loses a race. */
	releaseFree?(token: string): Promise<void>;
	/** Forget the free buckets given before `before`. */
	forgetFree(before: number): Promise<void>;
}

export interface UsageEntry {
	bytes: number;
	requests: number;
	at: number;
}

export interface Paid {
	store: Store;
	site: string;
	stripeKey: string;
	stripeWebhookSecret: string;
	stripeProduct: string;
	// the means to make buckets; without it nothing is sold
	buckets?: Buckets;
	// what network addresses are hashed with (HMAC) to count the free
	// storage each asks for; without it no storage is free
	addressKey?: string;
	fetch: typeof fetch;
	now: () => number;
	// Short-TTL per-isolate cache for advisory GET /api/storage analytics (plain data only).
	usageCache?: Map<string, UsageEntry>;
	// Background task hook (Worker `ctx.waitUntil`) for non-blocking webhook cleanup.
	waitUntil?: (promise: Promise<unknown>) => void;
	// Optional hook invoked by `daily()` to prune expired MCP auth codes and pairings.
	pruneMcp?: (now: number) => Promise<void>;
}

// What's sold: storage + hosted 24/7 remote MCP (AI access to your files), billed monthly or yearly
// (save 18% yearly), with a 14-day free trial on a first subscription.
type Interval = "month" | "year";
const TRIAL_DAYS = 14;
const PLANS: Record<string, { month: number; year: number; bytes: number }> = {
	"100gb": { month: 399, year: 3900, bytes: 100e9 },
	"500gb": { month: 999, year: 9900, bytes: 500e9 },
};
const sold = (plan: unknown): plan is string => typeof plan === "string" && Object.hasOwn(PLANS, plan);
const billingInterval = (value: unknown): Interval | null => (value === "month" || value === "year" ? value : null);
// how much storage a subscriber's plan holds: none on one from before storage was sold
const quotaOf = (s: Subscriber | null) => (s && sold(s.plan) ? PLANS[s.plan].bytes : 0);
export const hostedEndpoint = (p: Paid): string | null => (p.buckets ? endpoint(p.buckets) : null);
// Storage for anyone who asks, with no subscription.
const FREE_BYTES = 1e9;
// new free buckets a network may ask for in a day, and across all networks combined
const FREE_A_DAY = 3;
const FREE_GLOBAL_A_DAY = 50;
// 30-day R2 request ceilings per plan to cap runaway/abusive Class A/B operation costs
const MAX_REQUESTS: Record<string, number> = {
	free: 250_000,
	"100gb": 2_000_000,
	"500gb": 5_000_000,
};
const DAY = 24 * 3600;
// Minimum interval between active R2 key rotations on the same account.
export const ROTATION_COOLDOWN = 60;
// Short TTL for advisory GET /api/storage R2 GraphQL analytics (which already lag minutes).
const USAGE_TTL = 300;
const USAGE_CACHE_MAX = 1000;

async function cachedUsage(p: Paid, buckets: Buckets, bucket: string): Promise<{ bytes: number; requests: number }> {
	const now = p.now();
	const cache = p.usageCache;
	const key = `${buckets.account}:${bucket}`;
	const hit = cache?.get(key);
	if (hit && now >= hit.at && now - hit.at < USAGE_TTL) {
		return { bytes: hit.bytes, requests: hit.requests };
	}
	const fresh = await usage(buckets, p.fetch, bucket, now);
	if (cache) {
		cache.delete(key);
		cache.set(key, { bytes: fresh.bytes, requests: fresh.requests, at: now });
		if (cache.size > USAGE_CACHE_MAX) {
			const oldest = cache.keys().next().value;
			if (oldest !== undefined) cache.delete(oldest);
		}
	}
	return fresh;
}
// The plan an account's storage is on and what it holds: a subscription's while one with storage runs, else free.
const standing = (s: { status: string | null; plan?: string | null } | null) =>
	active(s) && sold(s.plan) ? { plan: s.plan, quota: PLANS[s.plan].bytes } : { plan: "free", quota: FREE_BYTES };
// More than a computer keeping to the quota ever puts there.
// three times the quota: past what honest computers reach (each stops at the room it last heard of, so a
// few adding at once can go over together), and still little for one that ignores the quota
const wellOver = (bytes: number, quota: number) => bytes > quota * 3;
const tooManyRequests = (requests: number, plan: string) => requests > (MAX_REQUESTS[plan] ?? MAX_REQUESTS.free);
const gb = (bytes: number) => `${Number((bytes / 1e9).toFixed(1))} GB`;
const UPGRADE = "`omacloud subscription plan 100gb` starts a 14-day free trial (100 GB + hosted remote MCP for $3.99/mo)";
// said where the paying is done: what ends with the subscription
const WITH_STORAGE_TRIAL =
	"14 days free, then renews until you cancel. Includes encrypted storage and 24/7 hosted remote MCP for AI access to your files. If the subscription ends while storage holds more than the free 1 GB, it is deleted: before you end it, `omacloud export --to` copies everything to storage of your own.";
const WITH_STORAGE =
	"Includes encrypted storage and 24/7 hosted remote MCP for AI access to your files. Your files are kept in storage Omacloud runs for you, encrypted so only your computers can read them. If the subscription ends while that storage holds more than the free 1 GB, it is deleted: before you end it, `omacloud export --to` copies everything to storage of your own.";

const utf8 = new TextEncoder();
const hex = (bytes: ArrayBuffer | Uint8Array) => [...new Uint8Array(bytes as ArrayBuffer)].map((b) => b.toString(16).padStart(2, "0")).join("");
const sha256 = (bytes: Uint8Array) => crypto.subtle.digest("SHA-256", bytes as BufferSource);

const json = (body: unknown, status = 200) =>
	new Response(JSON.stringify(body), {
		status,
		headers: { "content-type": "application/json", "cache-control": "no-store", "x-content-type-options": "nosniff" },
	});
const noStoreRedirect = (location: string, status = 303) =>
	new Response(null, {
		status,
		headers: { location, "cache-control": "no-store", "referrer-policy": "no-referrer", "x-content-type-options": "nosniff" },
	});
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
const active = <T extends { status: string | null }>(s: T | null): s is T => !!s && ["active", "trialing", "past_due"].includes(s.status ?? "");
export const isPaidSubscriber = (s: { status: string | null; plan?: string | null } | null): boolean => active(s) && sold(s.plan);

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

// A subscriber who stopped paying keeps what fits in the free quota: their storage stays, keys and all, as free
// storage. Storage holding more is deleted: the key is taken back now and R2 told to empty the bucket, which goes
// once it's empty (`sweep`).
async function end(p: Paid, id: string): Promise<void> {
	const kept = await p.store.storage(id);
	if (!kept || kept.ended || !p.buckets) return;
	const buckets = p.buckets;
	if (p.addressKey && (await usage(buckets, p.fetch, kept.bucket, p.now())).bytes <= FREE_BYTES) return;
	await Promise.all([
		dropKey(buckets, p.fetch, kept.key),
		kept.previous ? dropKey(buckets, p.fetch, kept.previous) : undefined,
		emptyBucket(buckets, p.fetch, kept.bucket),
	]);
	await p.store.putStorage({ ...kept, previous: null, ended: p.now(), record: null });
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

// Once a day (index.ts's `scheduled`). Any hosted storage that holds well over its plan's quota, which a computer
// keeping to the quota never puts there, has its keys taken back, and its row says so: no new key is handed out
// while it stays over. What it does is logged (`say`). The free buckets each network was given are forgotten after
// a day, and the emptied buckets of ended subscriptions are deleted.
export async function daily(p: Paid, say: (line: string) => void = console.log): Promise<void> {
	await p.store.forgetFree(p.now() - DAY);
	await p.pruneMcp?.(p.now());
	if (!p.buckets) return;
	const buckets = p.buckets;
	const activeBuckets = await p.store.inUse();
	let taken = 0;
	// one at a time: Cloudflare's analytics take only so many questions at once
	for (const row of activeBuckets) {
		const { status: _, plan: __, ...kept } = row;
		const { plan, quota } = standing(row);
		try {
			const held = await usage(buckets, p.fetch, kept.bucket, p.now());
			const overBytes = wellOver(held.bytes, quota);
			const overReqs = tooManyRequests(held.requests, plan);
			if (!overBytes && !overReqs) continue;
			await Promise.all([dropKey(buckets, p.fetch, kept.key), kept.previous ? dropKey(buckets, p.fetch, kept.previous) : undefined]);
			await p.store.putStorage({ ...kept, previous: null, overdrawn: p.now(), record: null });
			taken++;
			const label = plan === "free" ? `the free ${gb(quota)}` : `its ${gb(quota)} plan`;
			const why = overBytes ? `it holds ${gb(held.bytes)}, over ${label}` : `it made ${held.requests} requests in 30 days, over ${label}`;
			say(`took back the keys of ${kept.bucket}: ${why}`);
		} catch (e) {
			say(`couldn't check ${kept.bucket}: ${(e as Error).message}`);
		}
	}
	say(`daily check: ${activeBuckets.length} buckets measured, the keys of ${taken} taken back`);
	await sweep(p);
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
		const subId = String(o.subscription);
		const was = await p.store.subscriber(o.client_reference_id);
		// Skip overwriting an existing row for the same subscription so retried or delayed
		// checkout webhooks cannot resurrect canceled plans or revert upgrades/updates.
		if (!was || was.subscription !== subId) {
			const plan = sold(o.metadata?.plan) ? o.metadata.plan : undefined;
			const status = o.metadata?.trial === "1" ? "trialing" : "active";
			await p.store.putSubscriber({ id: o.client_reference_id, customer: String(o.customer), subscription: subId, status, until: 0, plan });
		}
	}
	if ((event.type === "customer.subscription.updated" || event.type === "customer.subscription.deleted") && typeof o.id === "string" && o.id) {
		const subId = o.id;
		const bySub = await p.store.bySubscription(subId);
		const metaSub = typeof o.metadata?.subscriber === "string" && /^[0-9a-f]{64}$/.test(o.metadata.subscriber) ? o.metadata.subscriber : null;
		const existing = bySub ?? (metaSub ? await p.store.subscriber(metaSub) : null);
		const s =
			existing ??
			(event.type === "customer.subscription.updated" && metaSub && typeof o.customer === "string" && o.customer
				? { id: metaSub, customer: o.customer, subscription: subId, status: "", until: 0, plan: undefined }
				: null);
		// Never let a stale webhook for an older subscription overwrite or tear down a newer active one.
		if (s && (bySub || !s.subscription || s.subscription === subId || !active(s))) {
			const status = event.type.endsWith("deleted") ? "canceled" : String(o.status);
			const until = Number(o.current_period_end ?? o.trial_end ?? o.items?.data?.[0]?.current_period_end ?? s.until);
			const plan = sold(o.metadata?.plan) ? o.metadata.plan : s.plan;
			const customer = typeof o.customer === "string" && o.customer ? o.customer : s.customer;
			const now = { ...s, customer, subscription: subId, status, until, plan };
			await p.store.putSubscriber(now);
			if (!active(now)) await end(p, s.id);
		}
	}
	if (p.waitUntil) {
		p.waitUntil(sweep(p).catch((e) => console.error("sweep failed:", e)));
	} else {
		await sweep(p);
	}
	return json({ received: true });
}

// The network an address stands for: an IPv4 address itself, an IPv6 one's /64, which one home or phone is given
// whole.
export function network(ip: string): string {
	if (!ip.includes(":")) return ip;
	const [head, tail] = ip.split("::");
	const left = head ? head.split(":") : [];
	const right = tail ? tail.split(":") : [];
	const groups = [...left, ...Array(Math.max(0, 8 - left.length - right.length)).fill("0"), ...right];
	return `${groups
		.slice(0, 4)
		.map((g) => parseInt(g, 16).toString(16))
		.join(":")}::/64`;
}

const b64url = (v: unknown, most: number): v is string => typeof v === "string" && v.length > 0 && v.length <= most && /^[A-Za-z0-9_-]+$/.test(v);

// What the site does for an account, by address; `null` if the request isn't for one of them.
export async function paid(p: Paid, req: Request): Promise<Response | null> {
	const url = new URL(req.url);
	const path = url.pathname;
	const subscribing = path.match(/^\/subscribe\/([0-9a-f]{64})$/);
	if (subscribing && req.method === "GET") {
		const id = subscribing[1];
		const existing = await p.store.subscriber(id);
		if (active(existing)) return noStoreRedirect(`${p.site}/subscribed`, 303);
		const plan = url.searchParams.get("plan") ?? "100gb";
		const interval = billingInterval(url.searchParams.get("interval") ?? "month");
		// storage is sold only where there are the means to give it
		if (!sold(plan) || !interval || !p.buckets) return refuse(404, "no_plan", "there's no such plan");
		// First-time subscribers get one 14-day card-upfront trial; returning previously canceled
		// accounts bill immediately (and keep cardless 100%-off promo support).
		const trial = !existing;
		const checkoutParams: Record<string, string> = {
			mode: "subscription",
			// the price is said here, not kept at Stripe: one place to change it
			"line_items[0][price_data][product]": p.stripeProduct,
			"line_items[0][price_data][currency]": "usd",
			"line_items[0][price_data][unit_amount]": String(PLANS[plan][interval]),
			"line_items[0][price_data][recurring][interval]": interval,
			"line_items[0][quantity]": "1",
			client_reference_id: id,
			"subscription_data[metadata][subscriber]": id,
			"subscription_data[metadata][plan]": plan,
			"subscription_data[metadata][interval]": interval,
			"metadata[plan]": plan,
			"metadata[interval]": interval,
			success_url: `${p.site}/subscribed?plan=${plan}`,
			cancel_url: `${p.site}/`,
			"custom_text[submit][message]": trial ? WITH_STORAGE_TRIAL : WITH_STORAGE,
			allow_promotion_codes: "true",
			payment_method_collection: trial ? "always" : "if_required",
		};
		if (trial) {
			checkoutParams["subscription_data[trial_period_days]"] = String(TRIAL_DAYS);
			checkoutParams["subscription_data[metadata][trial]"] = "1";
			checkoutParams["metadata[trial]"] = "1";
		}
		const session = await stripe(p, "checkout/sessions", checkoutParams);
		return noStoreRedirect(String(session.url), 303);
	}
	if (!path.startsWith("/api/")) return null;
	if (path === "/api/stripe" && req.method === "POST") return webhook(p, req);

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
		const subscriber = await p.store.subscriber(id);
		return json({
			active: active(subscriber),
			status: subscriber?.status ?? "none",
			until: subscriber?.until ?? 0,
			plan: active(subscriber) ? (subscriber.plan ?? "none") : "none",
			storage: active(subscriber) ? quotaOf(subscriber) : 0,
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
		if (!active(subscriber)) return refuse(402, "not_subscribed", "there's no subscription to change: `omacloud subscription plan 100gb`");
		const plan = sold(asked.plan) ? asked.plan : null;
		const wantedInterval = asked.interval === undefined ? undefined : billingInterval(asked.interval);
		if (!plan || wantedInterval === null || !p.buckets) return refuse(404, "no_plan", "there's no such plan");
		if (plan === subscriber.plan && wantedInterval === undefined) return json({ plan, changed: false });
		if (kept && !kept.ended) {
			const held = await usage(p.buckets, p.fetch, kept.bucket, p.now());
			if (held.bytes > PLANS[plan].bytes) {
				return refuse(409, "too_full", `the storage holds ${Math.ceil(held.bytes / 1e9)} GB, more than that plan's`);
			}
		}
		const now = await stripe(p, `subscriptions/${subscriber.subscription}`);
		const itemObj = now.items?.data?.[0];
		const item = itemObj?.id;
		if (typeof item !== "string") throw new Error("Stripe named no item on the subscription");
		const currentInterval = billingInterval(itemObj?.price?.recurring?.interval) ?? "month";
		const interval: Interval = wantedInterval ?? currentInterval;
		if (plan === subscriber.plan && interval === currentInterval) return json({ plan, interval, changed: false });
		await stripe(p, `subscriptions/${subscriber.subscription}`, {
			"items[0][id]": item,
			"items[0][price_data][product]": p.stripeProduct,
			"items[0][price_data][currency]": "usd",
			"items[0][price_data][unit_amount]": String(PLANS[plan][interval]),
			"items[0][price_data][recurring][interval]": interval,
			"metadata[subscriber]": id,
			"metadata[plan]": plan,
			"metadata[interval]": interval,
		});
		await p.store.putSubscriber({ ...subscriber, plan });
		return json({ plan, interval, changed: true, cents: PLANS[plan][interval], storage: PLANS[plan].bytes });
	}
	if (path === "/api/portal" && req.method === "POST") {
		const subscriber = await p.store.subscriber(id);
		if (!subscriber) return refuse(402, "not_subscribed", "there's no subscription to manage");
		const session = await stripe(p, "billing_portal/sessions", { customer: subscriber.customer, return_url: `${p.site}/` });
		return json({ url: session.url });
	}
	// the account's bucket: made the first time it's asked for, with its
	// key, which is given this once and kept nowhere here. Asked again, the
	// key is made anew and the old one taken back: for a computer set up
	// again from the recovery code, with no other left to give it the key.
	// Free without a subscription with storage, once the site can count
	// what each network asks for.
	if (path === "/api/storage" && p.buckets) {
		const [subscriber, kept] = await Promise.all([p.store.subscriber(id), p.store.storage(id)]);
		const { plan, quota } = standing(subscriber);
		if (plan === "free" && !p.addressKey) return refuse(402, "no_storage", "this needs a plan with storage: `omacloud subscription plan 100gb`");
		if (req.method === "GET") {
			// how full it is, for the computers to stop at the plan's size
			// (they are trusted to: the key itself has no limit, but the
			// daily check takes back the keys of free storage well over it),
			// and how many requests it took this month, to see what an
			// account costs; and the key a computer left, for one whose key
			// was taken back. `?usage=0` skips GraphQL analytics when only
			// bucket/record metadata is needed (e.g. browser recovery sign-in).
			const live = kept && !kept.ended ? kept : null;
			const skipUsage = url.searchParams.get("usage") === "0";
			const held = live && !skipUsage ? await cachedUsage(p, p.buckets, live.bucket) : { bytes: 0, requests: 0 };
			const record = live && !live.overdrawn ? (live.record ?? null) : null;
			return json({ bucket: kept?.bucket ?? null, endpoint: endpoint(p.buckets), plan, quota, used: held.bytes, requests: held.requests, record });
		}
		if (req.method === "POST") {
			if (plan === "free" && kept?.ended) {
				return refuse(409, "being_deleted", "the storage of the subscription that ended is still being deleted: try again tomorrow");
			}
			const now = p.now();
			if (kept?.overdrawn) {
				const held = await usage(p.buckets, p.fetch, kept.bucket, now);
				if (wellOver(held.bytes, quota)) {
					const most = plan === "free" ? `the free ${gb(quota)}: ${UPGRADE}` : `the plan's ${gb(quota)}`;
					return refuse(402, "over_quota", `the storage holds ${gb(held.bytes)}, more than ${most}`);
				}
				if (tooManyRequests(held.requests, plan)) {
					return refuse(429, "too_many_requests", `this storage made ${held.requests} requests in 30 days, over its plan's limit`);
				}
			} else if (kept && !kept.ended && kept.rotated_at && now >= kept.rotated_at && now - kept.rotated_at < ROTATION_COOLDOWN) {
				return refuse(429, "too_soon", "a storage key was just issued: wait a minute before rotating again");
			}
			// Atomically reserve a free-bucket slot in D1 before calling Cloudflare APIs
			// so concurrent requests cannot race past per-network or global daily limits.
			const address = plan === "free" && !kept ? await hmac(p.addressKey as string, network(req.headers.get("cf-connecting-ip") ?? "")) : null;
			let reservedFreeToken: string | null = null;
			if (address) {
				const since = now - DAY;
				if (p.store.reserveFree) {
					const slot = await p.store.reserveFree(address, now, since, FREE_A_DAY, FREE_GLOBAL_A_DAY);
					if (!slot.ok) {
						if (slot.reason === "too_many") {
							return refuse(429, "too_many", `this network has set up ${FREE_A_DAY} free accounts today: try again tomorrow, or ${UPGRADE}`);
						}
						return refuse(429, "free_paused", `free storage sign-ups hit today's limit: try again tomorrow, or ${UPGRADE}`);
					}
					reservedFreeToken = slot.token;
				} else {
					const [netCount, totalCount] = await Promise.all([
						p.store.freeGiven(address, since),
						p.store.freeGivenTotal ? p.store.freeGivenTotal(since) : Promise.resolve(0),
					]);
					if (netCount >= FREE_A_DAY) {
						return refuse(429, "too_many", `this network has set up ${FREE_A_DAY} free accounts today: try again tomorrow, or ${UPGRADE}`);
					}
					if (totalCount >= FREE_GLOBAL_A_DAY) {
						return refuse(429, "free_paused", `free storage sign-ups hit today's limit: try again tomorrow, or ${UPGRADE}`);
					}
				}
			}
			const releaseSlot = async () => {
				if (reservedFreeToken && p.store.releaseFree) {
					const tok = reservedFreeToken;
					reservedFreeToken = null;
					await p.store.releaseFree(tok).catch(() => undefined);
				}
			};
			const bucket = kept?.bucket ?? `omacloud-${id.slice(0, 32)}`;
			let mintedKeyId: string | null = null;
			try {
				await makeBucket(p.buckets, p.fetch, bucket, new URL(p.site).origin);
				const key = await makeKey(p.buckets, p.fetch, bucket);
				mintedKeyId = key.id;
				const live = kept && !kept.ended ? kept : null;
				// keys the daily check took back are gone already
				const keyed = live && !live.overdrawn ? live : null;
				const next: Storage = {
					subscriber: id,
					bucket,
					key: key.id,
					previous: keyed?.key ?? null,
					ended: 0,
					account: live?.account ?? null,
					sealed: live?.sealed ?? null,
					overdrawn: 0,
					record: null,
					rotated_at: now,
				};
				let committed: boolean;
				if (kept && p.store.rotateStorage) {
					committed = await p.store.rotateStorage(
						id,
						{ key: kept.key, ended: kept.ended, overdrawn: kept.overdrawn ?? 0 },
						next,
					);
				} else if (!kept && p.store.createStorage) {
					committed = await p.store.createStorage(next);
				} else {
					await p.store.putStorage(next);
					committed = true;
				}
				if (!committed) {
					// Lost a concurrent setup/rotation race: revoke the newly minted token immediately.
					await Promise.all([dropKey(p.buckets, p.fetch, key.id).catch(() => undefined), releaseSlot()]);
					mintedKeyId = null;
					return refuse(409, "conflict", "storage key was updated concurrently: try again");
				}
				mintedKeyId = null;
				if (address && !p.store.reserveFree) await p.store.noteFree(address, now);
				// the key before the last goes; the last still works (one that
				// ended had its keys taken back then)
				if (keyed?.previous) await dropKey(p.buckets, p.fetch, keyed.previous);
				return json({ bucket, endpoint: endpoint(p.buckets), region: "auto", access_key_id: key.id, secret_access_key: key.secret, plan, quota });
			} catch (err) {
				if (mintedKeyId) {
					await dropKey(p.buckets, p.fetch, mintedKeyId).catch(() => undefined);
				}
				await releaseSlot();
				throw err;
			}
		}
	}
	// the key a computer was just given, sealed by it for the account's
	// computers: kept for the key in use alone, so it's never an old one
	if (path === "/api/storage/key" && req.method === "PUT" && p.buckets) {
		const [kept, asked] = await Promise.all([p.store.storage(id), req.json().catch(() => ({})) as Promise<Record<string, unknown>>]);
		if (typeof asked.access_key_id !== "string" || typeof asked.record !== "string" || !asked.record || asked.record.length > 65536) {
			return refuse(400, "bad_key", "the key's id and its record, sealed");
		}
		if (!kept || kept.ended || kept.overdrawn || asked.access_key_id !== kept.key) {
			return refuse(409, "not_in_use", "that isn't the storage's key now");
		}
		await p.store.putStorage({ ...kept, record: asked.record });
		return json({ kept: true });
	}
	if (path === "/api/recovery" && req.method === "PUT" && p.buckets) {
		const [kept, asked] = await Promise.all([p.store.storage(id), req.json().catch(() => ({})) as Promise<Record<string, unknown>>]);
		if (!kept || kept.ended) return refuse(402, "no_storage", "this needs storage here: `omacloud init --provider omacloud`");
		if (typeof asked.account !== "string" || !/^[0-9a-f]{64}$/.test(asked.account) || !b64url(asked.sealed, 2048)) {
			return refuse(400, "bad_recovery", "the account's id and this key, sealed");
		}
		const other = await p.store.storageOf(asked.account);
		if (other && other.subscriber !== id) return refuse(409, "taken", "that account's storage is another subscription's");
		await p.store.putStorage({ ...kept, account: asked.account, sealed: asked.sealed });
		return json({ kept: true });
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
				db.prepare(
					"CREATE TABLE IF NOT EXISTS storage (subscriber TEXT PRIMARY KEY, bucket TEXT NOT NULL, key TEXT NOT NULL, previous TEXT, ended INTEGER NOT NULL, account TEXT, sealed TEXT, overdrawn INTEGER NOT NULL DEFAULT 0, record TEXT, rotated_at INTEGER NOT NULL DEFAULT 0)",
				),
				db.prepare("CREATE INDEX IF NOT EXISTS storage_account ON storage (account)"),
				db.prepare("CREATE INDEX IF NOT EXISTS storage_bucket ON storage (bucket)"),
				db.prepare("CREATE INDEX IF NOT EXISTS storage_ended ON storage (ended) WHERE ended > 0"),
				// the free buckets each network was given lately, under its keyed hash
				db.prepare("CREATE TABLE IF NOT EXISTS free_given (address TEXT NOT NULL, at INTEGER NOT NULL)"),
				db.prepare("CREATE INDEX IF NOT EXISTS free_given_address ON free_given (address, at)"),
			])
			.then(() =>
				// added after the tables were: one that has them already says so
				Promise.all(
					[
						"ALTER TABLE subscribers ADD COLUMN plan TEXT",
						"ALTER TABLE storage ADD COLUMN overdrawn INTEGER NOT NULL DEFAULT 0",
						"ALTER TABLE storage ADD COLUMN record TEXT",
						"ALTER TABLE storage ADD COLUMN rotated_at INTEGER NOT NULL DEFAULT 0",
					].map((sql) =>
						db
							.prepare(sql)
							.run()
							.catch(() => undefined),
					),
				),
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
	const runChanges = async (sql: string, ...args: unknown[]) => {
		await made();
		const res = await db.prepare(sql).bind(...args).run();
		return res.meta?.changes ?? 0;
	};
	const STORAGE = "subscriber, bucket, key, previous, ended, account, sealed, overdrawn, record, rotated_at";
	return {
		subscriber: (id) => one<Subscriber>("SELECT id, customer, subscription, status, until, plan FROM subscribers WHERE id = ?", id),
		bySubscription: (s) => one<Subscriber>("SELECT id, customer, subscription, status, until, plan FROM subscribers WHERE subscription = ?", s),
		putSubscriber: (s) => run("INSERT OR REPLACE INTO subscribers (id, customer, subscription, status, until, plan) VALUES (?, ?, ?, ?, ?, ?)", s.id, s.customer, s.subscription, s.status, s.until, s.plan ?? null),
		storage: (id) => one<Storage>(`SELECT ${STORAGE} FROM storage WHERE subscriber = ?`, id),
		endedStorage: () => all<Storage>(`SELECT ${STORAGE} FROM storage WHERE ended > 0`),
		storageOf: (account) => one<Storage>(`SELECT ${STORAGE} FROM storage WHERE account = ?`, account),
		storageByBucket: (bucket) => one<Storage>(`SELECT ${STORAGE} FROM storage WHERE bucket = ?`, bucket),
		putStorage: (s) =>
			run(
				`INSERT OR REPLACE INTO storage (${STORAGE}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
				s.subscriber,
				s.bucket,
				s.key,
				s.previous ?? null,
				s.ended,
				s.account ?? null,
				s.sealed ?? null,
				s.overdrawn ?? 0,
				s.record ?? null,
				s.rotated_at ?? 0,
			),
		createStorage: async (s) =>
			(await runChanges(
				`INSERT OR IGNORE INTO storage (${STORAGE}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
				s.subscriber,
				s.bucket,
				s.key,
				s.previous ?? null,
				s.ended,
				s.account ?? null,
				s.sealed ?? null,
				s.overdrawn ?? 0,
				s.record ?? null,
				s.rotated_at ?? 0,
			)) > 0,
		rotateStorage: async (subscriber, expected, next) =>
			(await runChanges(
				"UPDATE storage SET key = ?, previous = ?, ended = ?, account = ?, sealed = ?, overdrawn = ?, record = ?, rotated_at = ? WHERE subscriber = ? AND key = ? AND ended = ? AND overdrawn = ?",
				next.key,
				next.previous ?? null,
				next.ended,
				next.account ?? null,
				next.sealed ?? null,
				next.overdrawn ?? 0,
				next.record ?? null,
				next.rotated_at ?? 0,
				subscriber,
				expected.key,
				expected.ended,
				expected.overdrawn,
			)) > 0,
		dropStorage: (id) => run("DELETE FROM storage WHERE subscriber = ? AND ended > 0", id),
		inUse: () =>
			all<InUse>(
				"SELECT storage.*, subscribers.status, subscribers.plan FROM storage LEFT JOIN subscribers ON subscribers.id = storage.subscriber WHERE storage.ended = 0 AND storage.overdrawn = 0",
			),
		freeGiven: async (address, since) => (await one<{ n: number }>("SELECT COUNT(*) AS n FROM free_given WHERE address = ? AND at > ?", address, since))?.n ?? 0,
		freeGivenTotal: async (since) => (await one<{ n: number }>("SELECT COUNT(*) AS n FROM free_given WHERE at > ?", since))?.n ?? 0,
		noteFree: (address, at) => run("INSERT INTO free_given (address, at) VALUES (?, ?)", address, at),
		reserveFree: async (address, at, since, netLimit, globalLimit) => {
			const inserted = await one<{ id: number }>(
				`INSERT INTO free_given (address, at)
				SELECT ?, ?
				WHERE (SELECT COUNT(*) FROM free_given WHERE address = ? AND at > ?) < ?
				  AND (SELECT COUNT(*) FROM free_given WHERE at > ?) < ?
				RETURNING rowid AS id`,
				address,
				at,
				address,
				since,
				netLimit,
				since,
				globalLimit,
			);
			if (inserted) return { ok: true, token: String(inserted.id) };
			const netCount = (await one<{ n: number }>("SELECT COUNT(*) AS n FROM free_given WHERE address = ? AND at > ?", address, since))?.n ?? 0;
			return { ok: false, reason: netCount >= netLimit ? "too_many" : "free_paused" };
		},
		releaseFree: (token) => run("DELETE FROM free_given WHERE rowid = ?", Number(token)),
		forgetFree: (before) => run("DELETE FROM free_given WHERE at <= ?", before),
	};
}
