// Headers every HTML page gets: no sniffing, framing or referrer, HTTPS only.
// The CSP sets only directives that need no exception for the pages' inline
// script and style; a page that sets its own CSP keeps it.
export function secureDocument(response: Response, extra?: Record<string, string>): Response {
	if (!response.headers.get("content-type")?.includes("text/html")) return response;
	const headers = new Headers(response.headers);
	if (extra) {
		for (const [k, v] of Object.entries(extra)) headers.set(k, v);
	}
	headers.set("X-Content-Type-Options", "nosniff");
	headers.set("X-Frame-Options", "DENY");
	headers.set("Referrer-Policy", "no-referrer");
	headers.set("Permissions-Policy", "camera=(), microphone=(), geolocation=()");
	headers.set("Strict-Transport-Security", "max-age=31536000");
	if (!headers.has("Content-Security-Policy")) {
		headers.set("Content-Security-Policy", "base-uri 'self'; object-src 'none'; frame-ancestors 'none'");
	}
	return new Response(response.body, { status: response.status, statusText: response.statusText, headers });
}

// The browser page's policy, its only one (the page sets none of its own):
// this site's own scripts, styles and WebAssembly; pictures, sound and
// documents only as the page itself decrypted them; and requests only to this
// site (the WebAssembly, Google Drive's token at /google/token) and to storage
// over HTTPS (a bucket, Dropbox, Google Drive). When build-files.sh inlines the
// minified sign-in stylesheet, its SHA-256 hash is pinned here instead of
// 'unsafe-inline'.
export function filesCsp(styleHash = ""): string {
	const styleSrc = /^sha256-[A-Za-z0-9+/]+=*$/.test(styleHash) ? `style-src 'self' '${styleHash}'` : "style-src 'self'";
	return [
		"default-src 'none'",
		"script-src 'self' 'wasm-unsafe-eval'",
		"worker-src 'self'",
		styleSrc,
		"img-src 'self' blob:",
		"media-src 'self' blob:",
		"frame-src blob:",
		"manifest-src 'self'",
		"connect-src 'self' https:",
		"base-uri 'none'",
		"form-action 'none'",
		"frame-ancestors 'none'",
	].join("; ");
}

// What the page loads (scripts, styles, WebAssembly): served as what it is.
// Content-hashed assets under /assets/ and versioned WASM are cached immutably.
export function secureAsset(response: Response, immutable = false, defaultCacheControl?: string): Response {
	const headers = new Headers(response.headers);
	headers.set("X-Content-Type-Options", "nosniff");
	if (response.status === 200) {
		if (immutable) {
			headers.set("Cache-Control", "public, max-age=31536000, immutable");
		} else if (defaultCacheControl && !headers.has("Cache-Control")) {
			headers.set("Cache-Control", defaultCacheControl);
		}
	}
	return new Response(response.body, { status: response.status, statusText: response.statusText, headers });
}
