// Storage for a subscriber who has none of their own: a bucket in Omacloud's
// Cloudflare account, R2, and a key that reaches that bucket alone. The site
// makes both and hands the key to the subscriber's computer once; from then
// on it's a bucket like anyone's, read and written by their computers
// directly, holding what only they can decrypt. This site is never in the
// way of a file, and keeps the key's id, not its secret.

export interface Buckets {
	// a token that may make buckets and the tokens that are their keys
	token: string;
	account: string;
}

export interface BucketKey {
	id: string;
	secret: string;
}

const API = "https://api.cloudflare.com/client/v4";
// what R2 calls a key that reads and writes the objects of the buckets it names
const READ_WRITE = "Workers R2 Storage Bucket Item Write";

const hex = (bytes: ArrayBuffer) => [...new Uint8Array(bytes)].map((b) => b.toString(16).padStart(2, "0")).join("");

async function call(b: Buckets, net: typeof fetch, what: string, path: string, method: string, body?: unknown): Promise<{ status: number; ok: boolean; result: any; words: string }> {
	const response = await net(`${API}/accounts/${b.account}/${path}`, {
		method,
		headers: { authorization: `Bearer ${b.token}`, ...(body === undefined ? {} : { "content-type": "application/json" }) },
		body: body === undefined ? undefined : JSON.stringify(body),
	});
	const said = (await response.json().catch(() => null)) as { success?: boolean; result?: unknown; errors?: { message: string }[] } | null;
	const ok = response.ok && said?.success !== false;
	const words = `Cloudflare refused ${what}: ${said?.errors?.map((e) => e.message).join("; ") || `it answered ${response.status}`}`;
	return { status: response.status, ok, result: said?.result, words };
}

async function must(b: Buckets, net: typeof fetch, what: string, path: string, method: string, body?: unknown): Promise<any> {
	const answer = await call(b, net, what, path, method, body);
	if (!answer.ok) throw Object.assign(new Error(answer.words), { status: answer.status });
	return answer.result;
}

/** Where a computer reaches the buckets: R2's S3 address for the account. */
export const endpoint = (b: Buckets) => `https://${b.account}.r2.cloudflarestorage.com`;

/** Make the bucket `name`, readable and writable from the browser page at `origin`. One that's there already is kept, and no longer emptied if it was being. */
export async function makeBucket(b: Buckets, net: typeof fetch, name: string, origin: string): Promise<void> {
	const made = await call(b, net, "making the bucket", "r2/buckets", "POST", { name });
	if (!made.ok && made.status !== 409) throw Object.assign(new Error(made.words), { status: made.status });
	// Omacloud in a browser reads the bucket from this site's page
	await must(b, net, "letting the browser page read the bucket", `r2/buckets/${name}/cors`, "PUT", {
		rules: [{ allowed: { origins: [origin], methods: ["GET", "HEAD", "PUT"], headers: ["*"] }, exposeHeaders: ["ETag"], maxAgeSeconds: 3600 }],
	});
	// someone who subscribed again before their old bucket was gone
	await must(b, net, "keeping what goes in the bucket", `r2/buckets/${name}/lifecycle`, "PUT", { rules: [] });
}

/** A key that reads and writes the bucket `name`, and no other. */
export async function makeKey(b: Buckets, net: typeof fetch, name: string): Promise<BucketKey> {
	const groups = (await must(b, net, "naming the permission", `tokens/permission_groups?name=${encodeURIComponent(READ_WRITE)}`, "GET")) as { id: string; name: string }[];
	const group = groups.find((g) => g.name === READ_WRITE);
	if (!group) throw new Error(`Cloudflare has no permission named ${READ_WRITE}`);
	const token = (await must(b, net, "making the bucket's key", "tokens", "POST", {
		name: `omacloud storage ${name}`,
		policies: [{ effect: "allow", permission_groups: [{ id: group.id }], resources: { [`com.cloudflare.edge.r2.bucket.${b.account}_default_${name}`]: "*" } }],
	})) as { id: string; value: string };
	// R2's S3 key for a token: its id, and the SHA-256 of its value
	return { id: token.id, secret: hex(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(token.value))) };
}

/** Take a key back: what holds it is refused from then on. One already gone is gone. */
export async function dropKey(b: Buckets, net: typeof fetch, id: string): Promise<void> {
	const dropped = await call(b, net, "taking the bucket's key back", `tokens/${id}`, "DELETE");
	if (!dropped.ok && dropped.status !== 404) throw Object.assign(new Error(dropped.words), { status: dropped.status });
}

/** Have R2 delete everything in the bucket, which it does within a day or so: a bucket can only be deleted empty. */
export async function emptyBucket(b: Buckets, net: typeof fetch, name: string): Promise<void> {
	const emptied = await call(b, net, "emptying the bucket", `r2/buckets/${name}/lifecycle`, "PUT", {
		rules: [
			{
				id: "subscription ended",
				enabled: true,
				conditions: { prefix: "" },
				deleteObjectsTransition: { condition: { type: "Age", maxAge: 0 } },
				abortMultipartUploadsTransition: { condition: { type: "Age", maxAge: 0 } },
			},
		],
	});
	if (!emptied.ok && emptied.status !== 404) throw Object.assign(new Error(emptied.words), { status: emptied.status });
}

/** Delete the bucket; false while it still holds something. */
export async function dropBucket(b: Buckets, net: typeof fetch, name: string): Promise<boolean> {
	const dropped = await call(b, net, "deleting the bucket", `r2/buckets/${name}`, "DELETE");
	return dropped.ok || dropped.status === 404;
}
